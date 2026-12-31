//! Sealing the sandbox (`giong::sandbox::seal`). A sealed process stays
//! sealed, so every case runs in a copy of this test binary of its own: the
//! parent test starts it with `GIONG_SEAL_CASE` naming the case, and the
//! child runs only that case.
//!
//! Which layers apply depends on the kernel: seccomp on every kernel, the
//! Landlock domain where Landlock has ABI 8 (one call for every thread). Each
//! case checks what the kernel it runs on can do, as
//! `giong::sandbox::report()` describes it; with
//! `GIONG_TEST_EXPECT_SANDBOX=complete` a missing layer fails the case.

#![cfg(target_os = "linux")]

use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use giong::error::{self, Code};
use giong::sandbox::{FileAccess, Layer, LayerState, Network, Report, Sandbox};

const CASE: &str = "GIONG_SEAL_CASE";

/// Runs `case` in a child process; returns its stderr. Fails the test if
/// the child failed.
fn run_case(case: &str, env: &[(&str, &str)]) -> String {
    let exe = std::env::current_exe().unwrap();
    // LeakSanitizer checks for leaks at exit by attaching to the process
    // with ptrace, which a sealed process refuses (scripts/check.sh asan).
    let asan = match std::env::var("ASAN_OPTIONS") {
        Ok(o) => format!("{o} detect_leaks=0"),
        Err(_) => "detect_leaks=0".to_string(),
    };
    let out = Command::new(exe)
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(CASE, case)
        .env("ASAN_OPTIONS", asan)
        .env_remove("GIONG_SANDBOX")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "case {case} failed:\n{stdout}\n{stderr}"
    );
    stderr
}

/// The child: runs the case its parent named.
#[test]
fn child() {
    let Ok(case) = std::env::var(CASE) else {
        return;
    };
    match case.as_str() {
        "none" => case_none(),
        "no_network" => case_no_network(),
        "metrics" => case_metrics(),
        "before_seal" => case_before_seal(),
        #[cfg(feature = "unstable-grants")]
        "before_seal_granted" => case_before_seal_granted(),
        "no_layers" => case_no_layers(),
        "read_only_no_network" => case_read_only_no_network(),
        "read_write" => case_read_write(),
        "outer_filter" => case_outer_filter(),
        "audit" => case_audit(),
        "unsandboxed" => case_unsandboxed(),
        "require" => case_require(),
        #[cfg(feature = "unstable-grants")]
        "manifest" => case_manifest(),
        #[cfg(feature = "unstable-grants")]
        "learn" => case_learn(),
        #[cfg(feature = "unstable-grants")]
        "unsealed" => case_unsealed(),
        #[cfg(feature = "unstable-grants")]
        "root" => case_root(),
        #[cfg(feature = "unstable-grants")]
        "rename" => case_rename(),
        #[cfg(feature = "unstable-grants")]
        "stricter" => case_stricter(),
        #[cfg(feature = "unstable-grants")]
        "sealed_by_none" => case_sealed_by(FileAccess::None, false, FileAccess::None),
        #[cfg(feature = "unstable-grants")]
        "sealed_by_none_with_it" => case_sealed_by(FileAccess::None, true, FileAccess::None),
        #[cfg(feature = "unstable-grants")]
        "sealed_by_all" => case_sealed_by(FileAccess::ReadWrite, false, FileAccess::ReadOnly),
        #[cfg(feature = "unstable-grants")]
        "sealed_by_all_with_it" => {
            case_sealed_by(FileAccess::ReadWrite, true, FileAccess::ReadOnly)
        }
        #[cfg(feature = "unstable-grants")]
        "sealed_in_audit" => case_sealed_in_audit(),
        #[cfg(feature = "unstable-grants")]
        "sealed_before" => case_sealed_before(),
        #[cfg(feature = "unstable-grants")]
        "unix_bind" => case_unix_bind(),
        #[cfg(feature = "unstable-grants")]
        "connect_filter" => case_connect_filter(),
        #[cfg(feature = "unstable-grants")]
        "later_manifest" => case_later_manifest(false),
        #[cfg(feature = "unstable-grants")]
        "later_manifest_that_writes" => case_later_manifest(true),
        #[cfg(feature = "unstable-grants")]
        "granted_manifest" => case_granted("manifest"),
        #[cfg(feature = "grants")]
        "granted_seal" => case_granted("seal"),
        #[cfg(feature = "grants")]
        "granted_threads" => case_granted("threads"),
        other => panic!("unknown case {other}"),
    }
}

fn expect_complete() -> bool {
    std::env::var("GIONG_TEST_EXPECT_SANDBOX").as_deref() == Ok("complete")
}

fn state(report: &Report, layer: Layer) -> LayerState {
    report
        .layer(layer)
        .unwrap_or_else(|| panic!("no {layer:?} line: {report:?}"))
        .state
}

/// Checks the seal's lines: seccomp and the proof always, Landlock where
/// the kernel has it (or must, under `GIONG_TEST_EXPECT_SANDBOX=complete`).
/// Returns whether Landlock was applied.
fn check_sealed(report: &Report) -> bool {
    assert_eq!(
        state(report, Layer::Seccomp),
        LayerState::Applied,
        "{report:?}"
    );
    let landlock = state(report, Layer::Landlock);
    // Read-only access on a kernel without open filters (Linux 7.0) and
    // without a Landlock domain for every thread (ABI 8) leaves the rings
    // able to open for writing: the proof must find that door.
    let ring_door = report.files == FileAccess::ReadOnly
        && giong::driver_kind() == giong::DriverKind::IoUring
        && state(report, Layer::OpenFilters) == LayerState::Unavailable
        && landlock != LayerState::Applied;
    let proof = report.layer(Layer::SelfProof).unwrap();
    if ring_door {
        assert_eq!(proof.state, LayerState::Unavailable, "{report:?}");
        assert!(
            proof
                .detail
                .contains("openat /dev/null for writing (succeeded)"),
            "{report:?}"
        );
    } else {
        assert_eq!(proof.state, LayerState::Applied, "{report:?}");
    }
    let tried = proof.detail.contains("fchmod (an open file's mode)");
    assert_eq!(
        tried || ring_door,
        report.files != FileAccess::ReadWrite,
        "{report:?}"
    );
    if expect_complete() {
        assert_ne!(landlock, LayerState::Unavailable, "{report:?}");
    } else if landlock == LayerState::Unavailable {
        eprintln!("note: no Landlock domain on this kernel: {report:?}");
    }
    landlock == LayerState::Applied
}

/// On Linux 7.0 to 7.1.7 with per-task restrictions, the report names
/// CVE-2026-80713 (restrictions dropped across execve), closed by the seal.
fn check_advisories(report: &Report) {
    // SAFETY: `uname` fills the struct, all-zero being a valid start, and
    // NUL-terminates `release`.
    let release = unsafe {
        let mut u: libc::utsname = std::mem::zeroed();
        assert_eq!(libc::uname(&mut u), 0);
        std::ffi::CStr::from_ptr(u.release.as_ptr())
            .to_string_lossy()
            .into_owned()
    };
    let mut v = release
        .split(|c: char| !c.is_ascii_digit())
        .map(|p| p.parse::<u32>().unwrap_or(0));
    let v = (
        v.next().unwrap_or(0),
        v.next().unwrap_or(0),
        v.next().unwrap_or(0),
    );
    let task = state(report, Layer::TaskRestrictions) == LayerState::Applied;
    let cve = report.advisories.iter().find(|a| a.id == "CVE-2026-80713");
    if task && ((7, 0, 0)..(7, 1, 8)).contains(&v) {
        let cve = cve.unwrap_or_else(|| panic!("no advisory on {release}: {report:?}"));
        assert!(cve.mitigated, "{cve:?}");
    } else {
        assert!(cve.is_none(), "{release}: {report:?}");
    }
}

/// `err` is a refusal by a layer of the sandbox.
fn refused(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::EPERM | libc::EACCES))
}

/// Whether these changes of `file`, which is open, are refused: its mode, its
/// owner, its times, its extended attributes (access control lists and the
/// capabilities of a program are such) and its flags by `file_setattr`
/// (`ioctl` still changes those).
fn changes_refused(file: &std::fs::File) -> Vec<(&'static str, bool)> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{fchown, MetadataExt, PermissionsExt};
    let meta = file.metadata().unwrap();
    let mode = std::fs::Permissions::from_mode(meta.mode() & 0o7777);
    let fd = file.as_raw_fd();
    let name = c"user.giong".as_ptr();
    let value = b"x";
    // SAFETY: the name is NUL-terminated and `value` has the length passed.
    let set = unsafe { libc::fsetxattr(fd, name, value.as_ptr().cast(), value.len(), 0) };
    let set = (set == 0).then_some(()).ok_or_else(last_error);
    // SAFETY: as above.
    let removed = unsafe { libc::fremovexattr(fd, name) };
    let removed = (removed == 0).then_some(()).ok_or_else(last_error);
    // `file_setattr` (Linux 6.17), whose number is the same on every machine
    // and which the C library does not have. Without its argument it changes
    // nothing.
    let null = std::ptr::null::<libc::c_void>();
    // SAFETY: the path is NUL-terminated; the kernel refuses the null pointer.
    let flags = unsafe { libc::syscall(469, fd, c"".as_ptr(), null, 0, libc::AT_EMPTY_PATH) };
    let flags = (flags == 0).then_some(()).ok_or_else(last_error);
    [
        ("fchmod", file.set_permissions(mode)),
        ("fchown", fchown(file, Some(meta.uid()), Some(meta.gid()))),
        ("futimens", file.set_modified(meta.modified().unwrap())),
        ("fsetxattr", set),
        ("fremovexattr", removed),
        ("file_setattr", flags),
    ]
    .map(|(what, done)| (what, done.is_err_and(|e| refused(&e))))
    .to_vec()
}

fn last_error() -> std::io::Error {
    std::io::Error::last_os_error()
}

/// A new file in a directory of its own, open for reading and writing.
fn open_file(name: &str) -> std::fs::File {
    let dir = std::env::temp_dir().join(format!("giong-seal-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(true);
    options.open(dir.join("open.txt")).unwrap()
}

/// `file`, opened before the seal, can be used after it but not changed for
/// others.
fn only_its_contents_change(file: &std::fs::File) {
    for (what, refused) in changes_refused(file) {
        assert!(refused, "{what} of an open file");
    }
    file.write_all_at(b"written", 0).unwrap();
    file.set_len(4).unwrap();
    file.sync_all().unwrap();
    let mut got = [0; 8];
    assert_eq!(file.read_at(&mut got, 0).unwrap(), 4);
    assert_eq!(&got[..4], b"writ");
    assert_eq!(file.metadata().unwrap().len(), 4);
}

/// Starting a program fails, from a worker and from a new thread.
fn exec_is_refused() {
    let e = Command::new("/bin/sh")
        .arg("-c")
        .arg("true")
        .output()
        .unwrap_err();
    assert!(refused(&e), "{e}");
    let e = std::thread::spawn(|| Command::new("/bin/true").status().unwrap_err())
        .join()
        .unwrap();
    assert!(refused(&e), "{e}");
}

/// A TCP connection made before the seal keeps working after it.
async fn connected_pair() -> (giong::net::TcpStream, giong::net::TcpStream) {
    let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client = giong::net::TcpStream::connect(addr).await.unwrap();
    let server = listener.accept().await.unwrap();
    (client, server)
}

async fn round_trip(a: &giong::net::TcpStream, b: &giong::net::TcpStream) {
    a.write_all(&b"ping"[..]).await.0.unwrap();
    let mut got = Vec::new();
    while got.len() < 4 {
        let data = b.recv().await.unwrap();
        assert!(!data.is_empty());
        got.extend_from_slice(&data);
    }
    assert_eq!(got, b"ping");
}

/// Where the kernel gives neither layer, a best effort leaves files open, and
/// says so.
fn case_no_layers() {
    // An outer sandbox that refuses seccomp(2), as a container runtime's can.
    let op = |code: u32, k: u32| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    };
    let mut program = [
        // The system call's number is the first word of `seccomp_data`.
        op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0),
        libc::sock_filter {
            jf: 1,
            ..op(
                libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
                libc::SYS_seccomp as u32,
            )
        },
        op(
            libc::BPF_RET | libc::BPF_K,
            libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
        ),
        op(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: the program outlives the call, which copies it.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        let mode = libc::SECCOMP_MODE_FILTER;
        assert_eq!(libc::prctl(libc::PR_SET_SECCOMP, mode, &program), 0);
    }
    giong::Builder::new()
        .sandbox(Sandbox::best_effort())
        .block_on(async {
            let report = giong::sandbox::seal().await.unwrap();
            assert_eq!(state(&report, Layer::Seccomp), LayerState::Unavailable);
            let landlock = state(&report, Layer::Landlock) == LayerState::Applied;
            assert_eq!(std::fs::read("/proc/version").is_err(), landlock);
            assert_eq!(giong::sandbox::cannot_open_files(), landlock);
        })
        .unwrap();
}

fn case_none() {
    // Empty where no cgroup file system is mounted.
    let cgroup = std::fs::read("/proc/self/cgroup").unwrap();
    let file = open_file("none");
    #[cfg(feature = "unstable-grants")]
    let kept = memory_files();
    giong::Builder::new()
        .sandbox(Sandbox::best_effort())
        .block_on(async {
            let (a, b) = connected_pair().await;
            // Who is refused a file finds the seal to blame, at any moment.
            let blames = std::thread::spawn(|| {
                while std::fs::File::open("/proc/version").is_ok() {}
                giong::sandbox::cannot_open_files()
            });
            let report = giong::sandbox::seal().await.unwrap();
            assert!(blames.join().unwrap());
            let landlock = check_sealed(&report);
            assert_eq!(report.network, Network::Connect);
            check_advisories(&report);
            // Reports on every worker show the seal.
            let handle = giong::handle();
            for worker in 0..handle.workers() {
                let other = handle
                    .spawn_on(worker, || async { giong::sandbox::report().unwrap() })
                    .await
                    .unwrap();
                assert_eq!(state(&other, Layer::Seccomp), LayerState::Applied);
            }

            exec_is_refused();
            let e = std::fs::read("/proc/version").unwrap_err();
            assert!(refused(&e), "{e}");
            let e = std::fs::remove_file("/giong-seal-test-missing").unwrap_err();
            assert!(refused(&e), "{e}");
            only_its_contents_change(&file);
            // What giong-http's memory guard reads opens its way, for each
            // who asks whole from its start (its own tests ask for the
            // cgroups' files), and nothing else does.
            for _ in 0..2 {
                let read = |path| {
                    let mut text = vec![0; 4096];
                    let file = giong::observe::open_file(Path::new(path)).unwrap();
                    let n = file.read_at(&mut text, 0).unwrap();
                    text.truncate(n);
                    text
                };
                assert_eq!(read("/proc/self/cgroup"), cgroup);
                assert!(read("/proc/meminfo").starts_with(b"MemTotal:"));
            }
            let e = giong::observe::open_file(Path::new("/proc/version")).unwrap_err();
            assert!(refused(&e), "{e}");
            #[cfg(feature = "unstable-grants")]
            memory_files_under_a_grant(&kept).await;
            if landlock {
                // The runtime's own figures stay readable.
                assert!(std::fs::read_to_string("/proc/self/status").is_ok());
            }
            // Raw and netlink sockets are refused; TCP is not.
            // SAFETY: plain socket(2) calls; descriptors, if any, are closed.
            unsafe {
                let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, 0);
                assert_eq!(fd, -1);
                assert_eq!(*libc::__errno_location(), libc::EPERM);
            }
            assert_eq!(no_pair(libc::AF_UNIX, libc::SOCK_DGRAM), None);
            assert_eq!(no_pair(libc::AF_TIPC, libc::SOCK_RDM), Some(libc::EPERM));
            round_trip(&a, &b).await;
            let (c, d) = connected_pair().await;
            round_trip(&d, &c).await;
            // Names resolve with the configuration read before the seal.
            let addrs = giong::net::lookup_host("localhost:80").await.unwrap();
            assert!(addrs.into_iter().next().is_some());
            // Sealing again proves again.
            let again = giong::sandbox::seal().await.unwrap();
            assert_eq!(state(&again, Layer::SelfProof), LayerState::Applied);
        })
        .unwrap();
}

/// The error of `socketpair(2)`; `None` when it made one, which is closed.
fn no_pair(family: libc::c_int, ty: libc::c_int) -> Option<i32> {
    let mut fds = [-1; 2];
    // SAFETY: `fds` has room for the two descriptors, which are closed.
    unsafe {
        if libc::socketpair(family, ty | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) != 0 {
            return Some(*libc::__errno_location());
        }
        for fd in fds {
            libc::close(fd);
        }
    }
    None
}

/// The files of the process's memory cgroups that are there.
#[cfg(feature = "unstable-grants")]
fn memory_files() -> Vec<std::path::PathBuf> {
    let own = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    let mut files = Vec::new();
    for line in own.lines() {
        let (controllers, dir) = line.split_once(':').unwrap().1.split_once(':').unwrap();
        let root = match controllers {
            "" => "/sys/fs/cgroup",
            "memory" => "/sys/fs/cgroup/memory",
            _ => continue,
        };
        let dir = Path::new(root).join(dir.trim_start_matches('/'));
        files.push(dir.join("memory.stat"));
    }
    files.retain(|file| file.exists());
    files
}

/// A server that starts under a grant once the process is sealed: which
/// cgroups are the process's cannot be read any more, and `files` are known
/// by what the seal kept.
#[cfg(feature = "unstable-grants")]
async fn memory_files_under_a_grant(files: &[std::path::PathBuf]) {
    let grant = giong::grant::Grant::builder("nothing").build().unwrap();
    let open = || async {
        giong::observe::open_file(Path::new("/proc/meminfo")).unwrap();
        for file in files {
            giong::observe::open_file(file).unwrap();
        }
        let e = giong::observe::open_file(Path::new("/proc/version")).unwrap_err();
        assert!(giong::grant::is_refusal(&e), "{e}");
    };
    grant.scope(open).await;
}

fn case_no_network() {
    giong::Builder::new()
        .sandbox(Sandbox::best_effort().network(Network::None))
        .block_on(async {
            check_sealed(&giong::sandbox::seal().await.unwrap());
            std::fs::File::open("/proc/meminfo").unwrap_err();
            giong::observe::open_file(Path::new("/proc/meminfo")).unwrap();
        })
        .unwrap();
}

/// The process families of `/metrics` go on after the seal.
fn case_metrics() {
    /// The families of `text` that say how the process is, by name.
    fn process(text: &str) -> std::collections::BTreeMap<&str, f64> {
        let lines = text.lines().filter(|l| l.starts_with("process_"));
        let split = lines.map(|l| l.split_once(' ').unwrap());
        split.map(|(name, v)| (name, v.parse().unwrap())).collect()
    }
    giong::Builder::new()
        .sandbox(Sandbox::best_effort())
        .block_on(async {
            let registry = giong::metrics::Registry::new().with_runtime(&giong::handle());
            let before = registry.encode();
            let before = process(&before);
            assert_eq!(before.len(), 7, "{before:?}");
            check_sealed(&giong::sandbox::seal().await.unwrap());
            // The number of descriptors, by each way to it.
            let is_open = |fd: &i32| {
                // SAFETY: `F_GETFD` only reads the descriptor's flags.
                unsafe { libc::fcntl(*fd, libc::F_GETFD) != -1 }
            };
            let open = (0..4096).filter(is_open).count() as u64;
            std::thread::scope(|s| {
                let count = || (0..100).all(|_| giong::observe::open_fds() == Some(open));
                let counts: Vec<_> = (0..4).map(|_| s.spawn(count)).collect();
                counts.into_iter().for_each(|c| assert!(c.join().unwrap()));
            });
            // As many descriptors as before, but for those the seal keeps.
            let more: Vec<_> = (0..100)
                .map(|_| std::os::unix::net::UnixStream::pair().unwrap())
                .collect();
            let sealed = registry.encode();
            let sealed = process(&sealed);
            let names = |of: &std::collections::BTreeMap<&str, f64>| {
                of.keys().map(|k| k.to_string()).collect::<Vec<_>>()
            };
            assert_eq!(names(&sealed), names(&before));
            for same in ["process_start_time_seconds", "process_max_fds"] {
                assert_eq!(sealed[same], before[same], "{same}");
            }
            let opened = sealed["process_open_fds"] - before["process_open_fds"];
            assert!((200.0..260.0).contains(&opened), "{opened}");
            drop(more);
            let closed = registry.encode();
            let closed = process(&closed)["process_open_fds"];
            assert_eq!(closed, sealed["process_open_fds"] - 200.0);
            // The figures are read again, not remembered. A buffer that nothing
            // looks at is one the compiler may leave out.
            let mut heap = vec![0u8; 64 << 20];
            heap.iter_mut().step_by(4096).for_each(|b| *b = 1);
            std::hint::black_box(&mut heap);
            let grown = registry.encode();
            let grown = process(&grown)["process_resident_memory_bytes"];
            let sealed = sealed["process_resident_memory_bytes"];
            assert!(grown > sealed + f64::from(48 << 20), "{sealed} {grown}");
            drop(heap);
        })
        .unwrap();
}

fn case_before_seal() {
    static CALLED: Mutex<Vec<&str>> = Mutex::new(Vec::new());
    /// Notes the call and, after `ms`, that files can still be opened, or not
    /// when it is `late`.
    fn note(name: &'static str, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
        let opened = std::fs::File::open("/proc/version").is_ok();
        assert_eq!(opened, name != "late", "{name}");
        assert_eq!(opened, !giong::sandbox::cannot_open_files(), "{name}");
        CALLED.lock().unwrap().push(name);
    }
    giong::Builder::new()
        .workers(2)
        // The seals begin at once: neither waits for the other worker first.
        .sandbox(Sandbox::best_effort().network(Network::None))
        .build()
        .unwrap()
        .run(|_| async {
            static ASKED: std::sync::Once = std::sync::Once::new();
            ASKED.call_once(|| {
                giong::sandbox::before_seal(|| note("first", 0));
                giong::sandbox::before_seal(|| note("slow", 200));
            });
            // Two at once: both go on when the slow one is done.
            check_sealed(&giong::sandbox::seal().await.unwrap());
            assert!(giong::sandbox::cannot_open_files());
            assert_eq!(CALLED.lock().unwrap()[..2], ["first", "slow"]);
            // Each seal proves itself on both workers: neither leaves before.
            static SEALED: AtomicUsize = AtomicUsize::new(0);
            if SEALED.fetch_add(1, Ordering::Relaxed) == 1 {
                giong::handle().shutdown();
            }
            giong::shutdown_signal().await;
        })
        .unwrap();
    // Too late for the seal: called at once, and none of them again.
    giong::sandbox::before_seal(|| note("late", 0));
    assert_eq!(*CALLED.lock().unwrap(), ["first", "slow", "late"]);
}

/// Work under a capability grant has something done before the seal, which is
/// outside every grant. It is done under that work's own, it may ask for more
/// itself, and its panic is no loss of the service's.
#[cfg(feature = "unstable-grants")]
fn case_before_seal_granted() {
    use giong::grant::{is_refusal, Grant};
    static TRIED: Mutex<Vec<(&str, bool)>> = Mutex::new(Vec::new());
    fn listen(who: &'static str) {
        let refused = match giong::net::TcpListener::bind("127.0.0.1:0") {
            Ok(_) => false,
            Err(e) => {
                assert!(is_refusal(&e), "{who}: {e}");
                true
            }
        };
        TRIED.lock().unwrap().push((who, refused));
    }
    let sandbox = Sandbox::best_effort().network(Network::Connect);
    giong::Builder::new()
        .sandbox(sandbox)
        .block_on(async {
            let library = Grant::builder("library").build().unwrap();
            let work = async {
                listen("the work");
                giong::sandbox::before_seal(|| {
                    listen("its hook");
                    drop(giong::spawn(async { listen("a task of its hook") }));
                    giong::sandbox::before_seal(|| listen("a hook of its hook"));
                    panic!("the work's own");
                });
            };
            library.scope(|| work).await;
            giong::sandbox::before_seal(|| listen("a hook of the service"));
            check_sealed(&giong::sandbox::seal().await.unwrap());
            giong::yield_now().await;
        })
        .unwrap();
    let mut tried = TRIED.lock().unwrap().clone();
    tried.sort_unstable();
    let as_it_was = [
        ("a hook of its hook", true),
        ("a hook of the service", false),
        ("a task of its hook", true),
        ("its hook", true),
        ("the work", true),
    ];
    assert_eq!(tried, as_it_was);
}

fn case_read_only_no_network() {
    let dir = std::env::temp_dir().join(format!("giong-seal-ro-{}", std::process::id()));
    // Sealed, a run cannot clear up, and process numbers come round again.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), b"hello").unwrap();
    giong::Builder::new()
        .sandbox(
            Sandbox::best_effort()
                .files(FileAccess::ReadOnly)
                .network(Network::None),
        )
        .block_on(async {
            giong::sandbox::before_seal(|| panic!("nothing needs to be read before"));
            let file = open_file("ro");
            let open = giong::observe::open_fds().map(|n| n + 3);
            let (a, b) = connected_pair().await;
            // Another process's, such as the system's log.
            let log = std::os::unix::net::UnixDatagram::bind(dir.join("log")).unwrap();
            log.set_nonblocking(true).unwrap();
            let report = giong::sandbox::seal().await.unwrap();
            check_sealed(&report);
            assert!(!giong::sandbox::cannot_open_files());
            // The pair and the log, and no file that is kept.
            assert!(giong::observe::open_fds() <= open);
            assert_eq!(report.network, Network::None);
            exec_is_refused();
            assert_eq!(std::fs::read(dir.join("a.txt")).unwrap(), b"hello");
            assert_eq!(giong::fs::read(dir.join("a.txt")).await.unwrap(), b"hello");
            let e = std::fs::write(dir.join("a.txt"), b"no").unwrap_err();
            assert!(refused(&e), "{e}");
            let e = std::fs::remove_file(dir.join("a.txt")).unwrap_err();
            assert!(refused(&e), "{e}");
            only_its_contents_change(&file);
            // Connections made before the seal work; new ones cannot be made.
            round_trip(&a, &b).await;
            round_trip(&b, &a).await;
            let e = giong::net::TcpListener::bind("127.0.0.1:0").unwrap_err();
            assert!(refused(&e), "{e}");
            let e = std::net::TcpStream::connect(a.local_addr().unwrap()).unwrap_err();
            assert!(refused(&e), "{e}");
            // Nor by way of a pair: what a datagram socket of one sends goes
            // to any address.
            let sent = std::os::unix::net::UnixDatagram::pair()
                .and_then(|(one, _)| one.send_to(b"out", dir.join("log")));
            assert!(log.recv(&mut [0; 8]).is_err(), "a datagram got out");
            assert!(refused(&sent.unwrap_err()));
            assert_eq!(no_pair(libc::AF_UNIX, libc::SOCK_RAW), Some(libc::EPERM));
            // One of streams leads nowhere else, and still works.
            let (mut one, mut other) = std::os::unix::net::UnixStream::pair().unwrap();
            std::io::Write::write_all(&mut one, b"ping").unwrap();
            let mut got = [0; 4];
            std::io::Read::read_exact(&mut other, &mut got).unwrap();
            assert_eq!(&got, b"ping");
        })
        .unwrap();
}

/// A service whose unit has `SystemCallFilter=~@privileged`: systemd's filter
/// kills the process at the first such call, also when giong's refuses it.
fn case_outer_filter() {
    let privileged = [
        libc::SYS_fchown,
        libc::SYS_fchownat,
        libc::SYS_settimeofday,
        libc::SYS_clock_settime,
        libc::SYS_adjtimex,
        libc::SYS_clock_adjtime,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_reboot,
        libc::SYS_kexec_load,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_acct,
        libc::SYS_bpf,
        libc::SYS_capset,
        libc::SYS_chroot,
        libc::SYS_fanotify_init,
        libc::SYS_fanotify_mark,
        libc::SYS_open_by_handle_at,
        libc::SYS_pivot_root,
        libc::SYS_quotactl,
        libc::SYS_setdomainname,
        libc::SYS_sethostname,
        libc::SYS_setfsuid,
        libc::SYS_setgroups,
        libc::SYS_setresuid,
        libc::SYS_setreuid,
        libc::SYS_setuid,
        libc::SYS_vhangup,
    ];
    let op = |code: u32, jt, k| libc::sock_filter {
        code: code as u16,
        jt,
        jf: u8::from(jt == 0 && code & 7 == libc::BPF_JMP),
        k,
    };
    // The call's number is the first word of what a filter is given.
    let mut filter = vec![op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0)];
    for nr in privileged {
        filter.push(op(
            libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
            0,
            nr as u32,
        ));
        filter.push(op(
            libc::BPF_RET | libc::BPF_K,
            0,
            libc::SECCOMP_RET_KILL_PROCESS,
        ));
    }
    filter.push(op(libc::BPF_RET | libc::BPF_K, 0, libc::SECCOMP_RET_ALLOW));
    let prog = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: prctl with integers, then with a program that outlives the call.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        let mode = libc::SECCOMP_MODE_FILTER;
        assert_eq!(libc::prctl(libc::PR_SET_SECCOMP, mode, &prog), 0);
    }
    giong::Builder::new()
        .sandbox(Sandbox::best_effort())
        .block_on(async { check_sealed(&giong::sandbox::seal().await.unwrap()) })
        .unwrap();
}

fn case_read_write() {
    let dir = std::env::temp_dir().join(format!("giong-seal-rw-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    giong::Builder::new()
        .sandbox(Sandbox::best_effort().files(FileAccess::ReadWrite))
        .block_on(async {
            let report = giong::sandbox::seal().await.unwrap();
            check_sealed(&report);
            exec_is_refused();
            for (what, refused) in changes_refused(&open_file("rw-open")) {
                assert!(!refused, "{what} with every file operation allowed");
            }
            std::fs::write(dir.join("b.txt"), b"yes").unwrap();
            giong::fs::write(dir.join("c.txt"), &b"yes"[..])
                .await
                .unwrap();
            std::fs::remove_file(dir.join("b.txt")).unwrap();
            let (a, b) = connected_pair().await;
            round_trip(&a, &b).await;
        })
        .unwrap();
}

fn case_audit() {
    giong::Builder::new()
        .sandbox(Sandbox::audit())
        .block_on(async {
            let report = giong::sandbox::seal().await.unwrap();
            assert_eq!(
                state(&report, Layer::Seccomp),
                LayerState::Audit,
                "{report:?}"
            );
            assert_eq!(state(&report, Layer::Landlock), LayerState::Audit);
            assert_eq!(state(&report, Layer::SelfProof), LayerState::Audit);
            // Nothing is refused.
            assert!(std::fs::read_to_string("/proc/self/status").is_ok());
            assert!(!giong::sandbox::cannot_open_files());
            for (what, refused) in changes_refused(&open_file("audit")) {
                assert!(!refused, "{what} in audit mode");
            }
        })
        .unwrap();
}

fn case_unsandboxed() {
    giong::Builder::new()
        .block_on(async {
            let e = giong::sandbox::seal().await.unwrap_err();
            assert_eq!(error::code(&e), Some(Code::SandboxNotConfigured), "{e}");
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        })
        .unwrap();
}

fn case_require() {
    let started = giong::Builder::new()
        .sandbox(Sandbox::require())
        .block_on(async { giong::sandbox::seal().await });
    match started {
        Ok(Ok(report)) => {
            check_sealed(&report);
            assert_eq!(state(&report, Layer::Landlock), LayerState::Applied);
        }
        // The runtime did not start, or sealing it lacked a layer.
        Err(e) | Ok(Err(e)) => {
            assert!(!expect_complete(), "{e}");
            assert_eq!(error::code(&e), Some(Code::SandboxUnavailable), "{e}");
            eprintln!("note: Sandbox::require cannot be sealed here: {e}");
        }
    }
}

#[test]
fn sealing_refuses_exec_files_and_raw_sockets_and_proves_it() {
    run_case("none", &[]);
}

#[test]
fn sealing_with_no_network_and_no_files_keeps_the_memory_figures() {
    run_case("no_network", &[]);
}

#[test]
fn sealing_keeps_the_process_figures_of_the_metrics() {
    run_case("metrics", &[]);
}

#[test]
fn what_is_asked_for_before_the_seal_is_done_before_it() {
    run_case("before_seal", &[]);
}

#[test]
#[cfg(feature = "unstable-grants")]
fn what_granted_work_asks_for_before_the_seal_is_done_under_its_grant() {
    let stderr = run_case("before_seal_granted", &[]);
    assert!(stderr.contains("the work's own"), "{stderr}");
}

#[test]
fn a_best_effort_that_seals_nothing_leaves_files_open() {
    run_case("no_layers", &[]);
}

#[test]
fn sealing_with_no_network_keeps_connections_and_refuses_new_ones() {
    run_case("read_only_no_network", &[]);
}

#[test]
fn sealing_under_a_filter_that_kills_privileged_calls() {
    run_case("outer_filter", &[]);
}

#[test]
fn sealing_with_every_file_operation_still_refuses_exec() {
    run_case("read_write", &[]);
}

#[test]
fn sealing_on_the_epoll_driver_works_without_rings() {
    run_case("none", &[("GIONG_DRIVER", "epoll")]);
}

#[test]
fn sealing_in_audit_mode_refuses_nothing() {
    run_case("audit", &[]);
}

#[test]
fn sealing_without_a_sandbox_is_a_coded_error() {
    run_case("unsandboxed", &[]);
}

#[test]
fn sealing_a_required_sandbox_needs_every_layer() {
    run_case("require", &[]);
}

/// A free port of 127.0.0.1 and the socket that holds it: until that is
/// dropped the kernel gives the port to no other process, neither for port 0
/// nor for a connection. It never listens, so a listener that names the port
/// can still bind it (both set `SO_REUSEADDR`).
#[cfg(feature = "unstable-grants")]
fn held_port() -> (std::os::fd::OwnedFd, u16) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // SAFETY: plain socket calls; the descriptor is new and ours, and each
    // pointer is to a live value of the length passed.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        let socket = OwnedFd::from_raw_fd(fd);
        let fd = socket.as_raw_fd();
        let on: libc::c_int = 1;
        let r = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&raw const on).cast(),
            std::mem::size_of_val(&on) as libc::socklen_t,
        );
        assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
        let mut addr: libc::sockaddr_in = std::mem::zeroed();
        addr.sin_family = libc::AF_INET as libc::sa_family_t;
        addr.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
        let mut len = std::mem::size_of_val(&addr) as libc::socklen_t;
        let r = libc::bind(fd, (&raw const addr).cast(), len);
        assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
        let r = libc::getsockname(fd, (&raw mut addr).cast(), &mut len);
        assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
        (socket, u16::from_be(addr.sin_port))
    }
}

/// An effect manifest: outside its directories nothing by path (as
/// `FileAccess::None`), a directory read only, one read and write, and one
/// TCP port to listen on and connect to. Where Landlock covers every thread,
/// the seal keeps each to what the manifest says, inline, on the rings and
/// by system call; elsewhere the sandbox keeps `FileAccess::None` for the
/// directories too.
#[cfg(feature = "unstable-grants")]
fn case_manifest() {
    use giong::grant::{Access, Grant};
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    let base = tmp.join(format!("giong-manifest-{}", std::process::id()));
    let (ro, rw) = (base.join("ro"), base.join("rw"));
    std::fs::create_dir_all(&ro).unwrap();
    std::fs::create_dir_all(&rw).unwrap();
    std::fs::write(ro.join("data.txt"), b"seed").unwrap();
    let (_held, port) = held_port();
    let manifest = Grant::builder("service")
        .files(&ro, Access::ReadOnly)
        .files(&rw, Access::ReadWrite)
        .listen(&format!("127.0.0.1:{port}"))
        .connect(&format!("127.0.0.1:{port}"))
        .build()
        .unwrap();
    let (ro2, rw2) = (ro.clone(), rw.clone());
    giong::Builder::new()
        .sandbox(Sandbox::best_effort())
        .effects(manifest)
        .block_on(async move {
            let (ro, rw) = (ro2, rw2);
            // Before the seal, giong's own check follows the manifest.
            let before = giong::fs::read(ro.join("data.txt")).await;
            let file = open_file("manifest");
            let report = giong::sandbox::seal().await.unwrap();
            assert_eq!(report.files, FileAccess::None, "{report:?}");
            assert!(giong::sandbox::cannot_open_files());
            let landlock = state(&report, Layer::Landlock) == LayerState::Applied;
            let proof = report.layer(Layer::SelfProof).unwrap();
            if expect_complete() {
                assert!(landlock, "{report:?}");
            }
            if !landlock {
                // The sandbox keeps FileAccess::None for the directories,
                // and nothing keeps the ports: the proof says so.
                eprintln!("note: no Landlock domain on this kernel: {report:?}");
                let e = std::fs::write(rw.join("std.txt"), b"x").unwrap_err();
                assert!(refused(&e), "{e}");
                only_its_contents_change(&file);
                assert_eq!(proof.state, LayerState::Unavailable, "{report:?}");
                assert!(
                    proof
                        .detail
                        .contains("a TCP port the manifest does not list"),
                    "{report:?}"
                );
                return;
            }
            assert_eq!(before.unwrap(), b"seed");
            assert_eq!(proof.state, LayerState::Applied, "{report:?}");
            let landlock_line = &report.layer(Layer::Landlock).unwrap().detail;
            assert!(landlock_line.contains("effect manifest"), "{report:?}");

            // The read-only directory: reading, by system call and by giong.
            assert_eq!(std::fs::read(ro.join("data.txt")).unwrap(), b"seed");
            assert_eq!(giong::fs::read(ro.join("data.txt")).await.unwrap(), b"seed");
            let e = std::fs::OpenOptions::new()
                .write(true)
                .open(ro.join("data.txt"))
                .unwrap_err();
            assert!(refused(&e), "{e}");
            let e = giong::fs::write(ro.join("new.txt"), &b"x"[..])
                .await
                .unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");

            // The read-write directory: everything by path.
            std::fs::write(rw.join("std.txt"), b"std").unwrap();
            giong::fs::write(rw.join("giong.txt"), &b"giong"[..])
                .await
                .unwrap();
            assert_eq!(giong::fs::read(rw.join("std.txt")).await.unwrap(), b"std");
            std::fs::rename(rw.join("std.txt"), rw.join("moved.txt")).unwrap();
            std::fs::remove_file(rw.join("moved.txt")).unwrap();
            std::fs::remove_file(rw.join("giong.txt")).unwrap();

            // Landlock has no rule for modes, owners, times and attributes:
            // a directory to write in frees them everywhere, as documented.
            for (what, refused) in changes_refused(&file) {
                assert!(!refused, "{what} with a directory to write in");
            }
            let mode = std::fs::metadata(ro.join("data.txt"))
                .unwrap()
                .permissions();
            std::fs::set_permissions(ro.join("data.txt"), mode).unwrap();

            // Outside them: nothing (but /proc/self).
            let e = std::fs::read("/proc/version").unwrap_err();
            assert!(refused(&e), "{e}");
            let e = std::fs::write(base_of(&rw).join("beside.txt"), b"x").unwrap_err();
            assert!(refused(&e), "{e}");

            // The listed port, and no other.
            let listener = giong::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
            let client = giong::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let server = listener.accept().await.unwrap();
            round_trip(&client, &server).await;
            let other = if port == 65535 { port - 1 } else { port + 1 };
            let e = std::net::TcpListener::bind(("127.0.0.1", other)).unwrap_err();
            assert!(refused(&e), "{e}");
            let e = std::net::TcpStream::connect(("127.0.0.1", other)).unwrap_err();
            assert!(refused(&e), "{e}");

            exec_is_refused();
        })
        .unwrap();
}

#[cfg(feature = "unstable-grants")]
fn base_of(dir: &std::path::Path) -> std::path::PathBuf {
    dir.parent().unwrap().to_path_buf()
}

#[cfg(feature = "unstable-grants")]
#[test]
fn sealing_an_effect_manifest_keeps_each_directory_and_port_to_its_rule() {
    run_case("manifest", &[]);
}

/// A runtime with a manifest, and after it ones with a sandbox that forbids
/// more: the manifest is for the process, and gives the one that does not have
/// it nothing, and the one that has it nothing outside its directories.
#[cfg(feature = "unstable-grants")]
fn case_stricter() {
    use giong::grant::{Access, Grant};
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    let base = tmp.join(format!("giong-stricter-{}", std::process::id()));
    let (dir, file) = (base.join("dir"), base.join("file"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a"), "a").unwrap();
    std::fs::write(&file, "b").unwrap();
    let manifest = Grant::builder("service").files(&dir, Access::ReadOnly);
    let manifest = manifest.build().unwrap();
    let with = |files| Sandbox::best_effort().files(files);
    let try_both = |runtime: giong::Builder, says| {
        let (inside, outside) = (dir.join("a"), file.clone());
        let work = move || async move {
            assert_eq!(giong::sandbox::report().unwrap().files, says);
            let read = |path| async { giong::fs::read(path).await.map_err(|e| error::code(&e)) };
            (read(inside).await.is_ok(), read(outside).await)
        };
        // Each on a thread of its own: what a runtime takes from its thread
        // stays taken.
        let on = std::thread::spawn(|| runtime.block_on(work()).unwrap());
        on.join().unwrap()
    };
    let service = giong::Builder::new()
        .sandbox(with(FileAccess::ReadOnly))
        .effects(manifest.clone());
    let read = try_both(service, FileAccess::ReadOnly);
    assert_eq!(read, (true, Ok(b"b".to_vec())));
    let strict = || giong::Builder::new().sandbox(with(FileAccess::None));
    let refused = Err(Some(Code::SandboxDenied));
    let read = try_both(strict(), FileAccess::None);
    assert_eq!(read, (false, refused.clone()));
    let read = try_both(strict().effects(manifest), FileAccess::None);
    assert_eq!(read, (true, refused));
    std::fs::remove_dir_all(&base).unwrap();
}

/// The seal keeps the manifest's directories for the process whichever runtime
/// asks for it, and elsewhere what that one's sandbox has, `left` of the
/// `ReadOnly` of the first one with the manifest.
#[cfg(feature = "unstable-grants")]
fn case_sealed_by(own: FileAccess, has_it: bool, left: FileAccess) {
    use giong::grant::{Access, Grant};
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    let base = tmp.join(format!("giong-sealed-by-{}", std::process::id()));
    let (dir, other) = (base.join("dir"), base.join("other"));
    for dir in [&dir, &other] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("a"), "a").unwrap();
    }
    let manifest = Grant::builder("service").files(&dir, Access::ReadWrite);
    let manifest = manifest.build().unwrap();
    let with = |files| giong::Builder::new().sandbox(Sandbox::best_effort().files(files));
    let service = with(FileAccess::ReadOnly).effects(manifest.clone());
    service.block_on(async {}).unwrap();
    let sealer = with(own);
    let sealer = if has_it {
        sealer.effects(manifest)
    } else {
        sealer
    };
    let sealed = sealer.block_on(giong::sandbox::seal()).unwrap().unwrap();
    assert_eq!(sealed.files, left);
    // Without Landlock the directories get no more than all others do.
    let landlock = state(&sealed, Layer::Landlock) == LayerState::Applied;
    let reads = |dir: &Path| std::fs::read(dir.join("a")).is_ok();
    let writes = |dir: &Path| std::fs::write(dir.join("a"), "b").is_ok();
    let readable = left == FileAccess::ReadOnly;
    let of_dir = (reads(&dir), writes(&dir));
    assert_eq!(of_dir, (landlock || readable, landlock));
    assert_eq!((reads(&other), writes(&other)), (readable, false));
}

/// A manifest that comes after the seal opens nothing again, and the report
/// does not say so.
#[cfg(feature = "unstable-grants")]
fn case_sealed_before() {
    use giong::grant::{Access, Grant};
    let dir = std::env::temp_dir().canonicalize().unwrap();
    let with = |files| {
        let sandbox = Sandbox::best_effort().files(files);
        let runtime = giong::Builder::new().driver(giong::DriverKind::Epoll);
        runtime.sandbox(sandbox)
    };
    let manifest = Grant::builder("service").files(&dir, Access::ReadWrite);
    let manifest = manifest.build().unwrap();
    let sealed = with(FileAccess::None).block_on(giong::sandbox::seal());
    assert_eq!(sealed.unwrap().unwrap().files, FileAccess::None);
    for own in [FileAccess::ReadWrite, FileAccess::None] {
        let later = with(own).effects(manifest.clone());
        let report = later.block_on(async { giong::sandbox::report() });
        assert_eq!(report.unwrap().unwrap().files, FileAccess::None);
        assert!(std::fs::read_dir(&dir).is_err());
    }
}

/// A seal in audit mode takes nothing away, and the report of a later runtime
/// does not say so.
#[cfg(feature = "unstable-grants")]
fn case_sealed_in_audit() {
    use giong::grant::{Access, Grant};
    let dir = std::env::temp_dir().canonicalize().unwrap();
    let audit = Sandbox::audit().files(FileAccess::None);
    let sealed = giong::Builder::new().sandbox(audit);
    sealed.block_on(giong::sandbox::seal()).unwrap().unwrap();
    let manifest = Grant::builder("service").files(&dir, Access::ReadWrite);
    let later = Sandbox::best_effort().files(FileAccess::ReadWrite);
    let later = giong::Builder::new()
        .sandbox(later)
        .effects(manifest.build().unwrap());
    let report = later.block_on(async { giong::sandbox::report() });
    assert_eq!(report.unwrap().unwrap().files, FileAccess::ReadWrite);
    assert!(std::fs::read_dir("/").is_ok());
}

/// Learning mode: nothing is refused, and each effect is written as a
/// manifest line when the runtime ends.
#[cfg(feature = "unstable-grants")]
fn case_learn() {
    use giong::grant::Grant;
    let learned = std::path::PathBuf::from(std::env::var("GIONG_EFFECTS_LEARN").unwrap());
    let base = learned.parent().unwrap().to_path_buf();
    let (ro, out, spawned) = (base.join("ro"), base.join("out"), base.join("spawned"));
    let (far, way) = (base.join("far"), base.join("way"));
    for d in [&ro, &out, &spawned, &far] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(far.join("data.txt"), b"seed").unwrap();
    std::os::unix::fs::symlink("far", &way).unwrap();
    std::fs::write(ro.join("data.txt"), b"seed").unwrap();
    std::fs::write(spawned.join("data.txt"), b"seed").unwrap();
    // The manifest allows only reading `ro`: the run must still do the rest.
    let manifest = Grant::builder("service").files(&ro, giong::grant::Access::ReadOnly);
    let manifest = manifest.build().unwrap();
    let (ro2, out2, spawned2) = (ro.clone(), out.clone(), spawned.clone());
    let port = giong::Builder::new()
        .sandbox(Sandbox::require().network(Network::None))
        .effects(manifest)
        .block_on(async move {
            let report = giong::sandbox::seal().await.unwrap();
            assert_eq!(
                state(&report, Layer::Landlock),
                LayerState::Audit,
                "{report:?}"
            );
            assert_eq!(
                giong::fs::read(ro2.join("data.txt")).await.unwrap(),
                b"seed"
            );
            giong::fs::write(out2.join("new.txt"), &b"x"[..])
                .await
                .unwrap();
            // Names from requests: one that ends its line and goes on with
            // rules, one that is a rule for all beneath it.
            let name = "a read-only\nrun /bin/sh\nconnect *.example.com:*\nfiles /x";
            assert!(giong::fs::read(ro2.join(name)).await.is_err());
            assert!(giong::fs::read(ro2.join("a#b/c")).await.is_err());
            // A directory that is there, and has such a name.
            let named = ro2.with_file_name("b read-only\nrun /bin/sh #");
            std::fs::create_dir_all(&named).unwrap();
            assert!(giong::fs::read(named.join("c")).await.is_err());
            // What no rule can give: a file in `/dev`.
            giong::fs::metadata("/dev/null").await.unwrap();
            giong::companion::check_name("*.example.com", 443).unwrap();
            // A link: a rule is for where it leads.
            giong::fs::read(way.join("data.txt")).await.unwrap();
            let run = |program: &std::path::Path| {
                let command = std::process::Command::new(program);
                giong::grant::check(giong::grant::Effect::run(&command)).unwrap();
            };
            run("/bin/true".as_ref());
            // What no rule can name: another program in each process.
            run("/proc/self/exe".as_ref());
            // A program and a socket that the service could replace.
            run(&out2.join("new.txt"));
            let socket = out2.join("app.sock");
            let listener = giong::net::UnixListener::bind(&socket).unwrap();
            giong::net::UnixStream::connect(&socket).await.unwrap();
            drop(listener);
            // A spawned task runs under the learning grant too.
            let f = spawned2.join("data.txt");
            giong::spawn(async move { giong::fs::read(f).await.unwrap() })
                .await
                .unwrap();
            let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let accept = giong::spawn(async move { listener.accept().await.map(drop) });
            giong::net::TcpStream::connect(format!("localhost:{port}"))
                .await
                .unwrap();
            accept.await.unwrap().unwrap();
            port
        })
        .unwrap();
    let text = std::fs::read_to_string(&learned).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    for want in [
        format!("files {} read-only", ro.display()),
        format!("files {} read-only", spawned.display()),
        format!("files {} read-write", out.display()),
        format!("files {} read-only", far.display()),
        "run /bin/true".to_string(),
        "listen 127.0.0.1:0".to_string(),
        format!("connect localhost:{port}"),
        format!(
            "files \"{}/b read-only\\x0arun /bin/sh #\" read-only",
            base.display()
        ),
    ] {
        assert!(lines.contains(&want.as_str()), "no {want:?} in:\n{text}");
    }
    // The address `localhost` resolved to is the name's: no line of its own.
    assert!(
        !lines
            .iter()
            .any(|l| l.starts_with("connect 127.0.0.1:") || l.starts_with("connect [::1]:")),
        "{text}"
    );
    // The lines are a manifest, and none is a rule that somebody else wrote.
    let g = Grant::builder("learned").rules(&text).build();
    g.unwrap_or_else(|e| panic!("{e}\n{text}"));
    let foreign = ["run /bin/sh", "connect *", "files /x"];
    for foreign in [&foreign[..], &["files /dev", "run /proc", "#"]].concat() {
        assert!(!lines.iter().any(|l| l.starts_with(foreign)), "{text}");
    }
    let left_out = [format!("run {}", out.display()), "connect_unix".into()];
    for left_out in left_out
        .iter()
        .chain([&format!("files {}/way", base.display())])
    {
        assert!(!text.contains(left_out.as_str()), "{text}");
    }
}

/// A manifest that widens the start-up layers (Landlock ABI 8 only), in a
/// runtime that ends unsealed: said on stderr.
#[cfg(feature = "unstable-grants")]
fn case_unsealed() {
    use giong::grant::{Access, Grant};
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    let dir = tmp.join(format!("giong-unsealed-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = Grant::builder("service")
        .files(&dir, Access::ReadWrite)
        .build()
        .unwrap();
    giong::Builder::new()
        .sandbox(Sandbox::best_effort().files(FileAccess::ReadOnly))
        .effects(manifest)
        .block_on(async {})
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// giong's own check of the manifest before the seal, for opens beneath a
/// `Root`: audited, so that no layer of the kernel answers in its place.
#[cfg(feature = "unstable-grants")]
fn case_root() {
    use giong::fs::Root;
    use giong::grant::{Access, Grant};
    let base = std::env::temp_dir().join(format!("giong-root-{}", std::process::id()));
    let (ro, rw) = (base.join("ro"), base.join("rw"));
    std::fs::create_dir_all(&ro).unwrap();
    std::fs::create_dir_all(&rw).unwrap();
    let (ro, rw) = (ro.canonicalize().unwrap(), rw.canonicalize().unwrap());
    let manifest = Grant::builder("service")
        .files(&ro, Access::ReadOnly)
        .files(&rw, Access::ReadWrite)
        .build()
        .unwrap();
    giong::Builder::new()
        .sandbox(Sandbox::audit())
        .effects(manifest)
        .block_on(async {
            std::env::set_current_dir("/").unwrap();
            let root = Root::new(&rw).await.unwrap();
            drop(root.create("allowed-from-elsewhere").await.unwrap());
            // Where the process is does not widen a rule.
            std::env::set_current_dir(&rw).unwrap();
            let root = Root::new(&ro).await.unwrap();
            drop(root.create("not-allowed").await.unwrap());
        })
        .unwrap();
    std::env::set_current_dir("/").unwrap();
    let _ = std::fs::remove_dir_all(&base);
}

/// The same check for a rename, which changes two directories.
#[cfg(feature = "unstable-grants")]
fn case_rename() {
    use giong::grant::{Access, Grant};
    let base = std::env::temp_dir().join(format!("giong-rename-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("data")).unwrap();
    let base = base.canonicalize().unwrap();
    let data = base.join("data");
    let manifest = Grant::builder("service").files(&data, Access::ReadWrite);
    giong::Builder::new()
        .sandbox(Sandbox::audit())
        .effects(manifest.build().unwrap())
        .block_on(async {
            let steps = [
                (data.join("1"), data.join("inside")),
                (data.join("2"), base.join("replaced")),
                (base.join("taken"), data.join("3")),
            ];
            for (from, to) in steps {
                std::fs::write(&from, "x").unwrap();
                giong::fs::rename(from, to).await.unwrap();
            }
        })
        .unwrap();
    let _ = std::fs::remove_dir_all(&base);
}

/// The same check for the file a Unix socket makes: refused where the
/// manifest does not have the directory, and nothing new in a sandbox without
/// one.
#[cfg(feature = "unstable-grants")]
fn case_unix_bind() {
    use giong::error::Code;
    use giong::grant::{Access, Grant};
    use giong::ipc::IpcListener;
    use giong::net::{UnixDatagram, UnixListener};
    let base = std::env::temp_dir().join(format!("giong-ub-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("data")).unwrap();
    std::fs::create_dir_all(base.join("other")).unwrap();
    let base = base.canonicalize().unwrap();
    let manifest = Grant::builder("service").files(base.join("data"), Access::ReadWrite);
    let manifest = manifest.build().unwrap();
    let bind_all = |dir: &std::path::Path| {
        let addr = std::os::unix::net::SocketAddr::from_pathname(dir.join("addr.sock")).unwrap();
        [
            UnixListener::bind(dir.join("listener.sock")).map(drop),
            UnixListener::bind_addr(&addr).map(drop),
            UnixDatagram::bind(dir.join("datagram.sock")).map(drop),
            IpcListener::bind(dir.join("ipc.sock"), 4096).map(drop),
            giong::companion::EntryAt::new(&dir.join("entry.sock"), "create").map(drop),
        ]
        .map(|bound| bound.map_err(|e| error::code(&e)))
    };
    let run = |builder: giong::Builder, dir: &'static str| {
        let bound = builder
            .block_on(async { bind_all(&base.join(dir)) })
            .unwrap();
        let files = std::fs::read_dir(base.join(dir)).unwrap().count();
        for file in std::fs::read_dir(base.join(dir)).unwrap() {
            std::fs::remove_file(file.unwrap().path()).unwrap();
        }
        (bound, files)
    };
    let enforcing = || giong::Builder::new().sandbox(Sandbox::best_effort());
    assert_eq!(run(enforcing(), "other"), ([Ok(()); 5], 4));
    let refused = ([Err(Some(Code::SandboxDenied)); 5], 0);
    let with = || enforcing().effects(manifest.clone());
    assert_eq!(run(with(), "other"), refused);
    assert_eq!(run(with(), "data"), ([Ok(()); 5], 4));
    // One without the manifest: its own sandbox refuses this no more than
    // without one.
    assert_eq!(run(enforcing(), "other"), refused);
    assert_eq!(run(enforcing(), "data"), ([Ok(()); 5], 4));
    let audit = giong::Builder::new().sandbox(Sandbox::audit());
    assert_eq!(run(audit.effects(manifest), "other"), ([Ok(()); 5], 4));
    let _ = std::fs::remove_dir_all(&base);
}

/// Work under a capability grant is the first to give a runtime a sandbox,
/// one that forbids nothing: a runtime of its own, on a blocking thread. The
/// service, which comes after it, has to get the sandbox it asks for.
#[cfg(feature = "grants")]
fn case_granted(first: &'static str) {
    use giong::grant::Grant;
    let grant = |label: &str| Grant::builder(label).build().unwrap();
    let lax = move || {
        let every = match first {
            "threads" => Sandbox::best_effort(),
            _ => Sandbox::audit(),
        };
        let runtime = giong::Builder::new().sandbox(every.files(FileAccess::ReadWrite));
        match first {
            #[cfg(feature = "unstable-grants")]
            "manifest" => runtime.effects(grant("own")).block_on(async { Ok(()) }),
            _ => runtime.block_on(async {
                if first == "seal" {
                    giong::sandbox::seal().await?;
                }
                Ok(())
            }),
        }
        .and_then(|done| done)
        .map_err(|e: std::io::Error| error::code(&e))
    };
    let tried = giong::block_on(grant("library").scope(|| async {
        let tried = giong::spawn_blocking(lax).await.unwrap();
        #[cfg(feature = "unstable-grants")]
        let said = giong::grant::recent_decisions();
        #[cfg(not(feature = "unstable-grants"))]
        let said = ();
        Ok::<_, std::io::Error>((tried, said))
    }));

    let service = std::thread::spawn(|| {
        let runtime = giong::Builder::new();
        let runtime = runtime.sandbox(Sandbox::best_effort().files(FileAccess::None));
        #[cfg(feature = "unstable-grants")]
        let runtime = runtime.effects(Grant::builder("service").build().unwrap());
        runtime
            .block_on(async {
                let e = giong::fs::read("/etc/hostname").await.unwrap_err();
                assert_eq!(error::code(&e), Some(Code::SandboxDenied), "{e}");
                giong::sandbox::seal().await.unwrap()
            })
            .unwrap()
    });
    let report = service.join().unwrap();
    let seccomp = state(&report, Layer::Seccomp);
    assert_eq!(seccomp, LayerState::Applied, "{report:?}");
    let threads = report.layer(Layer::TaskRestrictions).unwrap();
    assert!(!threads.detail.contains("another runtime"), "{threads:?}");

    // What the process has one of, the work was refused; a sandbox for its
    // own runtime is its own business.
    let (tried, said) = tried.unwrap();
    let refused = first != "threads";
    let expected = if refused {
        Err(Some(Code::GrantDenied))
    } else {
        Ok(())
    };
    assert_eq!(tried, expected);
    #[cfg(not(feature = "unstable-grants"))]
    let () = said;
    #[cfg(feature = "unstable-grants")]
    {
        let said: Vec<_> = said.iter().map(|d| (d.effect, &*d.target)).collect();
        let what = match first {
            "manifest" => &[("settle", "the effect manifest of the process")][..],
            "seal" => &[("settle", "the seal of the process")],
            _ => &[],
        };
        assert_eq!(said, what);
    }
}

#[test]
#[cfg(feature = "grants")]
fn work_under_a_grant_does_not_choose_the_sandbox_of_the_process() {
    #[cfg(feature = "unstable-grants")]
    run_case("granted_manifest", &[]);
    for case in ["granted_seal", "granted_threads"] {
        run_case(case, &[]);
    }
}

#[test]
#[cfg(feature = "unstable-grants")]
fn a_manifest_covers_a_root_by_where_it_is() {
    let stderr = run_case("root", &[]);
    assert!(!stderr.contains("allowed-from-elsewhere"), "{stderr}");
    assert!(stderr.contains("/ro/not-allowed"), "{stderr}");
}

#[test]
#[cfg(feature = "unstable-grants")]
fn a_manifest_covers_both_ends_of_a_rename() {
    let stderr = run_case("rename", &[]);
    assert!(!stderr.contains("/data/"), "{stderr}");
    assert!(stderr.contains("/taken"), "{stderr}");
    assert!(stderr.contains("/replaced"), "{stderr}");
}

/// On epoll giong's own check is all there is before the seal: io_uring's
/// restrictions refuse it in any case.
#[test]
#[cfg(feature = "unstable-grants")]
fn a_manifest_gives_a_stricter_runtime_nothing() {
    run_case("stricter", &[("GIONG_DRIVER", "epoll")]);
    run_case("stricter", &[]);
}

#[test]
#[cfg(feature = "unstable-grants")]
fn a_manifest_and_a_seal_come_from_different_runtimes() {
    for case in [
        "sealed_by_none",
        "sealed_by_none_with_it",
        "sealed_by_all",
        "sealed_by_all_with_it",
        "sealed_before",
        "sealed_in_audit",
    ] {
        run_case(case, &[("GIONG_DRIVER", "epoll")]);
        run_case(case, &[]);
    }
}

#[test]
#[cfg(feature = "unstable-grants")]
fn a_manifest_covers_where_a_unix_socket_is_bound() {
    let stderr = run_case("unix_bind", &[]);
    assert!(!stderr.contains("/data/"), "{stderr}");
    assert!(stderr.contains("/other/listener.sock"), "{stderr}");
}

#[test]
#[cfg(feature = "unstable-grants")]
fn a_learning_run_refuses_nothing_and_writes_each_effect_as_a_manifest_line() {
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    let base = tmp.join(format!("giong-learn-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let learned = base.join("effects.learned");
    let _ = std::fs::remove_file(&learned);
    let stderr = run_case(
        "learn",
        &[("GIONG_EFFECTS_LEARN", learned.to_str().unwrap())],
    );
    assert!(stderr.contains("GIONG_EFFECTS_LEARN is set"), "{stderr}");
    let left_out = "an effect of this run is not in the file";
    assert_eq!(stderr.matches(left_out).count(), 1, "{stderr}");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
#[cfg(feature = "unstable-grants")]
fn a_widening_manifest_in_a_runtime_that_ends_unsealed_is_said() {
    let stderr = run_case("unsealed", &[]);
    if expect_complete() {
        assert!(stderr.contains("the process was never sealed"), "{stderr}");
    }
}

/// The running kernel's version, from `uname`.
#[cfg(feature = "unstable-grants")]
fn kernel_version() -> (u32, u32, u32) {
    // SAFETY: `uname` fills the struct, all-zero being a valid start, and
    // NUL-terminates `release`.
    let release = unsafe {
        let mut u: libc::utsname = std::mem::zeroed();
        assert_eq!(libc::uname(&mut u), 0);
        std::ffi::CStr::from_ptr(u.release.as_ptr())
            .to_string_lossy()
            .into_owned()
    };
    let mut v = release
        .split(|c: char| !c.is_ascii_digit())
        .map(|p| p.parse::<u32>().unwrap_or(0));
    let mut next = || v.next().unwrap_or(0);
    (next(), next(), next())
}

/// A manifest whose connect rules are all addresses: the rings refuse a
/// connect anywhere else from start-up (Linux 7.2.11), and the seal leaves
/// no `connect(2)`.
#[cfg(feature = "unstable-grants")]
fn case_connect_filter() {
    use giong::grant::Grant;
    let allowed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (a, o) = (allowed.local_addr().unwrap(), other.local_addr().unwrap());
    let manifest = Grant::builder("service")
        .connect(&format!("127.0.0.1:{}", a.port()))
        .build()
        .unwrap();
    giong::Builder::new()
        .sandbox(Sandbox::best_effort())
        .effects(manifest)
        .block_on(async move {
            let report = giong::sandbox::report().unwrap();
            let line = report.layer(Layer::ConnectFilters).unwrap().clone();
            let filtered = line.state == LayerState::Applied;
            let kernel = kernel_version();
            let io_uring = giong::driver_kind() == giong::DriverKind::IoUring;
            if io_uring && expect_complete() && kernel >= (7, 2, 11) {
                assert!(filtered, "{report:?}");
            }
            // An epoll worker connects with connect(2).
            assert!(io_uring || !filtered, "{report:?}");
            if kernel < (7, 2, 11) {
                assert_ne!(line.state, LayerState::Applied, "{report:?}");
            }
            // Before the seal: the listed address, and only it, on the
            // rings.
            giong::net::TcpStream::connect(a).await.unwrap();
            let e = giong::net::TcpStream::connect(o).await;
            if filtered {
                let e = e.unwrap_err();
                assert_eq!(e.raw_os_error(), Some(libc::EACCES), "{e}");
            } else {
                eprintln!("note: no connect filter here: {line:?}");
                e.unwrap();
            }
            let report = giong::sandbox::seal().await.unwrap();
            let seccomp = report.layer(Layer::Seccomp).unwrap();
            let proof = report.layer(Layer::SelfProof).unwrap();
            if filtered {
                assert!(
                    seccomp.detail.contains("connect (connects go through"),
                    "{report:?}"
                );
                assert!(
                    proof
                        .detail
                        .contains("an address the manifest does not list"),
                    "{report:?}"
                );
                assert_eq!(proof.state, LayerState::Applied, "{report:?}");
                // connect(2) is gone; the rings still reach the listed
                // address.
                let e = std::net::TcpStream::connect(a).unwrap_err();
                assert_eq!(e.raw_os_error(), Some(libc::EPERM), "{e}");
                giong::net::TcpStream::connect(a).await.unwrap();
                let e = giong::net::TcpStream::connect(o).await.unwrap_err();
                assert!(refused(&e), "{e}");
            }
        })
        .unwrap();
    drop((allowed, other));
}

/// Runtimes without a manifest, then one with: the filter that the manifest
/// needs is on the thread's new rings too, not only on the worker's own.
#[cfg(feature = "unstable-grants")]
fn case_later_manifest(writes: bool) {
    use giong::grant::{Access, Grant};
    let bind = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (allowed, other) = (bind(), bind());
    let (a, o) = (allowed.local_addr().unwrap(), other.local_addr().unwrap());
    let state = || {
        let report = giong::sandbox::report().unwrap();
        report.layer(Layer::ConnectFilters).unwrap().state
    };
    for _ in 0..2 {
        let state = giong::Builder::new()
            .sandbox(Sandbox::best_effort())
            .block_on(async { state() })
            .unwrap();
        assert_eq!(state, LayerState::NotNeeded);
    }
    let mut manifest = Grant::builder("service").connect(&format!("127.0.0.1:{}", a.port()));
    if writes {
        // More than the runtimes before it had: the thread cannot have it.
        manifest = manifest.files(std::env::temp_dir(), Access::ReadWrite);
    }
    giong::Builder::new()
        .sandbox(Sandbox::best_effort())
        .effects(manifest.build().unwrap())
        .block_on(async move {
            if state() != LayerState::Applied {
                eprintln!("note: no connect filter here");
                return;
            }
            // A runtime of the same thread's child, with a ring of its own.
            let connect = |to| {
                std::thread::spawn(move || {
                    giong::block_on(async move {
                        let stream = giong::net::TcpStream::connect(to).await;
                        stream.map(drop).map_err(|e| e.raw_os_error())
                    })
                })
                .join()
                .unwrap()
            };
            assert_eq!(connect(a), Ok(()));
            assert_eq!(connect(o), Err(Some(libc::EACCES)));
        })
        .unwrap();
    drop((allowed, other));
}

#[test]
#[cfg(feature = "unstable-grants")]
fn a_manifest_that_comes_later_holds_on_new_rings_too() {
    run_case("later_manifest", &[]);
    run_case("later_manifest_that_writes", &[]);
}

#[test]
#[cfg(feature = "unstable-grants")]
fn a_manifest_of_addresses_keeps_ring_connects_to_them() {
    run_case("connect_filter", &[]);
}
