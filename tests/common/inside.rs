//! One test in a process of its own that has a private network: names there
//! lead to an address of that network, as those of a cluster do, and to the
//! metadata service of a cloud. The system answers for a name by its
//! `/etc/hosts`, so that the process has a directory with one for its root.
//! Included with `#[path]` by giong-http's tests too.

use std::io::{self, Read};
use std::os::unix::fs::chroot;
use std::process::{Command, Stdio};

/// The address of this machine in the private network, where servers of the
/// test are reached.
pub const ADDRESS: &str = "10.9.8.7";

/// Another address of this machine there, an ordinary one: of a range that is
/// for examples (RFC 5737).
#[allow(dead_code)] // not every test that includes this has two servers
pub const ORDINARY: &str = "203.0.113.9";

const CASE: &str = "GIONG_TEST_INSIDE";
const NOT_HERE: &str = "a network and a root of its own are not permitted here";

/// Runs the test named `test` again in such a process, where this returns
/// true and the names in `hosts` (as in `/etc/hosts`) are there. In the first
/// process it returns false once the other one has passed, or where the system
/// permits no such process, which is a note on standard error.
pub fn inside(test: &str, hosts: &str) -> bool {
    if std::env::var_os(CASE).is_none() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--nocapture", "--test-threads=1"])
            .env(CASE, test)
            // LeakSanitizer cannot look where there is no `/proc`.
            .env("ASAN_OPTIONS", "detect_leaks=0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = String::new();
        let stderr = child.stderr.as_mut().unwrap();
        stderr.read_to_string(&mut said).unwrap();
        let passed = child.wait().unwrap().success();
        let _ = std::fs::remove_dir_all(root(child.id()));
        assert!(passed, "{said}");
        if said.contains(NOT_HERE) {
            eprintln!("skipped: {NOT_HERE}");
        }
        return false;
    }
    let root = root(std::process::id());
    std::fs::create_dir_all(root.join("etc")).unwrap();
    std::fs::write(root.join("etc/hosts"), hosts).unwrap();
    std::fs::write(root.join("etc/nsswitch.conf"), "hosts: files\n").unwrap();
    // SAFETY: takes no pointer. This process is this one test.
    let own = match unsafe { libc::unshare(libc::CLONE_NEWNET) } {
        0 => chroot(&root),
        _ => Err(io::Error::last_os_error()),
    };
    if let Err(e) = own {
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
        eprintln!("{NOT_HERE}");
        return false;
    }
    std::env::set_current_dir("/").unwrap();
    // With the interface comes 127.0.0.1.
    interface("lo", libc::SIOCSIFFLAGS as _, |request| {
        request.ifr_ifru.ifru_flags = libc::IFF_UP as _;
    });
    let own_address = |name: &str, ip: &str| {
        interface(name, libc::SIOCSIFADDR as _, |request| {
            let ip: std::net::Ipv4Addr = ip.parse().unwrap();
            let address = libc::sockaddr_in {
                sin_family: libc::AF_INET as _,
                sin_port: 0,
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(ip.octets()),
                },
                sin_zero: [0; 8],
            };
            // SAFETY: a `sockaddr` may be any 16 bytes, which these are.
            request.ifr_ifru.ifru_addr =
                unsafe { std::mem::transmute::<libc::sockaddr_in, libc::sockaddr>(address) };
        })
    };
    own_address("lo:1", ADDRESS);
    own_address("lo:2", ORDINARY);
    true
}

fn root(process: u32) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("giong-inside-{process}"))
}

/// Makes one request about the interface `name`, which `fill` completes.
fn interface(name: &str, request: libc::c_ulong, fill: impl FnOnce(&mut libc::ifreq)) {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    // SAFETY: a request of zeros is one of an interface without a name.
    let mut about: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in about.ifr_name.iter_mut().zip(name.bytes()) {
        *to = from as _;
    }
    fill(&mut about);
    let socket = std::os::fd::AsRawFd::as_raw_fd(&socket);
    // SAFETY: the request is a whole one, and lives through the call.
    let done = unsafe { libc::ioctl(socket, request as _, &about) };
    assert_eq!(done, 0, "{name}: {}", io::Error::last_os_error());
}
