//! The seccomp layer of [`seal`](super::seal): a classic BPF program that
//! refuses the system calls through which a sealed process could reach past
//! its rings ("the ring is the only door").
//!
//! It is a list of doors, not a list of everything a process may call: the
//! allocator, threads, timers, the vault of `giong-tls` (`memfd_secret`,
//! `pkey_mprotect`, `mseal`) and reading, writing, sending and receiving on
//! a descriptor the process already has keep working. What it refuses, with
//! `EPERM`:
//!
//! - running another program (`execve`, `execveat`), which also closes the
//!   hole of CVE-2026-80713 (Linux 7.0 to 7.1.7 drop per-task io_uring
//!   restrictions across `execve`);
//! - reading or changing another process (`ptrace`, `process_vm_readv`,
//!   `process_vm_writev`, `pidfd_getfd`, `kcmp`);
//! - creating a ring (`io_uring_setup`): the workers' rings exist, and a new
//!   one would not carry their restrictions on a kernel before 7.0;
//! - the kernel's administrative surface: mounts and namespaces, modules,
//!   `kexec`, `bpf`, `perf_event_open`, `userfaultfd`, keyrings, swap,
//!   `reboot`, `syslog`, `acct`, quotas, port I/O, file handles;
//! - namespaces through `clone` (its flags are tested); `clone3`, whose
//!   flags sit behind a pointer, fails with `ENOSYS` so that the C library
//!   falls back to `clone`;
//! - operations by path beyond the sandbox's
//!   [`FileAccess`](super::FileAccess): opening (by the open's flags, which
//!   the program can test), creating, removing, renaming, linking,
//!   truncating by path, changing modes, owners, times, extended attributes
//!   and flags;
//! - changing the mode, owner, times and extended attributes of a file that
//!   is open, unless the sandbox allows every operation by path. A service
//!   could otherwise open a file it only reads to others, as its owner or as
//!   root, and as root make a program run as root for anyone. The contents
//!   can still be written through a descriptor that is open for writing, and
//!   the `chattr` flags changed, by `ioctl`;
//! - new sockets beyond the sandbox's [`Network`](super::Network): none at
//!   all with [`Network::None`](super::Network::None) (and no `connect`,
//!   `bind` or `listen`); with [`Network::Connect`](super::Network::Connect)
//!   only Unix, IPv4 and IPv6 sockets of the stream, datagram and
//!   sequenced-packet types. The type is masked with `SOCK_TYPE_MASK` here
//!   first: the flags `SOCK_NONBLOCK` and `SOCK_CLOEXEC` share the word, the
//!   mistake of CVE-2026-99803 in the kernel's own io_uring socket filters;
//! - pairs of sockets (`socketpair`) by the same rule. With
//!   [`Network::None`](super::Network::None) a pair of Unix streams (or of
//!   sequenced packets) can still be made: it leads nowhere but to its other
//!   end. One of datagrams cannot, since `sendto` on it takes the address of
//!   any other Unix datagram socket of the machine; `SOCK_RAW` is the second
//!   name of that type.
//!
//! The program first checks the architecture (anything but the native one,
//! such as 32-bit `int 0x80` calls on x86-64, is refused) and refuses x32
//! system call numbers.

use std::io;

use super::{FileAccess, Network};

/// `struct seccomp_data` offsets: `nr`, `arch`, then `args[i]` (the low 32
/// bits on these little-endian machines).
const DATA_NR: u32 = 0;
const DATA_ARCH: u32 = 4;
const fn data_arg(i: u32) -> u32 {
    16 + 8 * i
}

const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_LOG: u32 = 0x7ffc_0000;
const SECCOMP_SET_MODE_FILTER: u32 = 1;
const SECCOMP_FILTER_FLAG_TSYNC: u32 = 1;

/// `SOCK_TYPE_MASK` in `include/linux/net.h`.
const SOCK_TYPE_MASK: u32 = 0xf;
/// The `CLONE_NEW*` flags and `CLONE_NEWTIME`'s bit: a clone with any of
/// them makes a namespace.
const CLONE_NAMESPACES: u32 = 0x0000_0080 // CLONE_NEWTIME
    | 0x0002_0000 // CLONE_NEWNS
    | 0x0200_0000 // CLONE_NEWCGROUP
    | 0x0400_0000 // CLONE_NEWUTS
    | 0x0800_0000 // CLONE_NEWIPC
    | 0x1000_0000 // CLONE_NEWUSER
    | 0x2000_0000 // CLONE_NEWPID
    | 0x4000_0000; // CLONE_NEWNET

/// The system call numbers the program names, for one architecture. `None`
/// where the architecture does not have the call (arm64 has no `open`).
/// From `arch/x86/entry/syscalls/syscall_64.tbl` and
/// `scripts/syscall.tbl` (arm64: the `common`, `64`, `renameat`, `rlimit`
/// and `memfd_secret` ABIs), Linux 7.4.
#[derive(Clone, Copy)]
pub(crate) struct Calls {
    pub(crate) audit_arch: u32,
    /// The x32 bit, or 0 where there is no x32.
    pub(crate) x32_bit: u32,
    pub(crate) clone: u32,
    pub(crate) clone3: u32,
    pub(crate) open: Option<u32>,
    pub(crate) openat: u32,
    pub(crate) openat2: u32,
    pub(crate) creat: Option<u32>,
    pub(crate) socket: u32,
    pub(crate) socketpair: u32,
    pub(crate) connect: u32,
    pub(crate) bind: u32,
    pub(crate) listen: u32,
    /// Refused whatever the sandbox allows.
    pub(crate) always: &'static [u32],
    /// Changes by path, refused unless the sandbox allows
    /// [`FileAccess::ReadWrite`].
    pub(crate) path_changes: &'static [u32],
    /// Changes of who may use an open file, refused as those by path are:
    /// extended attributes hold access control lists and the capabilities of
    /// programs. (`futimens` is `utimensat`, among those by path.)
    pub(crate) open_file_changes: &'static [u32],
}

#[cfg(target_arch = "x86_64")]
pub(crate) const NATIVE: Option<Calls> = Some(X86_64);
#[cfg(target_arch = "aarch64")]
pub(crate) const NATIVE: Option<Calls> = Some(AARCH64);
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) const NATIVE: Option<Calls> = None;

#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
pub(crate) const X86_64: Calls = Calls {
    audit_arch: 0xc000_003e,
    x32_bit: 0x4000_0000,
    clone: 56,
    clone3: 435,
    open: Some(2),
    openat: 257,
    openat2: 437,
    creat: Some(85),
    socket: 41,
    socketpair: 53,
    connect: 42,
    bind: 49,
    listen: 50,
    always: &[
        59,  // execve
        322, // execveat
        101, // ptrace
        310, // process_vm_readv
        311, // process_vm_writev
        438, // pidfd_getfd
        312, // kcmp
        425, // io_uring_setup
        165, // mount
        166, // umount2
        155, // pivot_root
        161, // chroot
        272, // unshare
        308, // setns
        442, // mount_setattr
        429, // move_mount
        428, // open_tree
        467, // open_tree_attr
        430, // fsopen
        431, // fsconfig
        432, // fsmount
        433, // fspick
        246, // kexec_load
        320, // kexec_file_load
        175, // init_module
        313, // finit_module
        176, // delete_module
        321, // bpf
        298, // perf_event_open
        323, // userfaultfd
        250, // keyctl
        248, // add_key
        249, // request_key
        163, // acct
        167, // swapon
        168, // swapoff
        169, // reboot
        179, // quotactl
        443, // quotactl_fd
        103, // syslog
        172, // iopl
        173, // ioperm
        303, // name_to_handle_at
        304, // open_by_handle_at
        134, // uselib
        153, // vhangup
    ],
    path_changes: &[
        83,  // mkdir
        258, // mkdirat
        84,  // rmdir
        87,  // unlink
        263, // unlinkat
        82,  // rename
        264, // renameat
        316, // renameat2
        86,  // link
        265, // linkat
        88,  // symlink
        266, // symlinkat
        76,  // truncate
        90,  // chmod
        268, // fchmodat
        452, // fchmodat2
        92,  // chown
        94,  // lchown
        260, // fchownat
        133, // mknod
        259, // mknodat
        132, // utime
        235, // utimes
        280, // utimensat
        261, // futimesat
        188, // setxattr
        189, // lsetxattr
        197, // removexattr
        198, // lremovexattr
        463, // setxattrat
        466, // removexattrat
        469, // file_setattr
    ],
    open_file_changes: &[
        91,  // fchmod
        93,  // fchown
        190, // fsetxattr
        199, // fremovexattr
    ],
};

#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
pub(crate) const AARCH64: Calls = Calls {
    audit_arch: 0xc000_00b7,
    x32_bit: 0,
    clone: 220,
    clone3: 435,
    open: None,
    openat: 56,
    openat2: 437,
    creat: None,
    socket: 198,
    socketpair: 199,
    connect: 203,
    bind: 200,
    listen: 201,
    always: &[
        221, // execve
        281, // execveat
        117, // ptrace
        270, // process_vm_readv
        271, // process_vm_writev
        438, // pidfd_getfd
        272, // kcmp
        425, // io_uring_setup
        40,  // mount
        39,  // umount2
        41,  // pivot_root
        51,  // chroot
        97,  // unshare
        268, // setns
        442, // mount_setattr
        429, // move_mount
        428, // open_tree
        467, // open_tree_attr
        430, // fsopen
        431, // fsconfig
        432, // fsmount
        433, // fspick
        104, // kexec_load
        294, // kexec_file_load
        105, // init_module
        273, // finit_module
        106, // delete_module
        280, // bpf
        241, // perf_event_open
        282, // userfaultfd
        219, // keyctl
        217, // add_key
        218, // request_key
        89,  // acct
        224, // swapon
        225, // swapoff
        142, // reboot
        60,  // quotactl
        443, // quotactl_fd
        116, // syslog
        264, // name_to_handle_at
        265, // open_by_handle_at
        58,  // vhangup
    ],
    path_changes: &[
        34,  // mkdirat
        35,  // unlinkat
        38,  // renameat
        276, // renameat2
        37,  // linkat
        36,  // symlinkat
        45,  // truncate
        53,  // fchmodat
        452, // fchmodat2
        54,  // fchownat
        33,  // mknodat
        88,  // utimensat
        5,   // setxattr
        6,   // lsetxattr
        14,  // removexattr
        15,  // lremovexattr
        463, // setxattrat
        466, // removexattrat
        469, // file_setattr
    ],
    open_file_changes: &[
        52, // fchmod
        55, // fchown
        7,  // fsetxattr
        16, // fremovexattr
    ],
};

/// What the program refuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Policy {
    pub(crate) files: FileAccess,
    pub(crate) network: Network,
    /// Landlock refuses opens by path (the layer applied with file rules):
    /// read-only opens and `openat2` may then pass seccomp, and Landlock
    /// decides by path.
    pub(crate) landlock_files: bool,
    /// Refuse `connect(2)`: the rings' connect filter keeps connects to the
    /// effect manifest's addresses, and this leaves no other way.
    pub(crate) rings_connect_only: bool,
    /// Log instead of refusing (audit mode).
    pub(crate) audit: bool,
}

/// A classic BPF instruction (`struct sock_filter`).
type Insn = libc::sock_filter;

const LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
const ALU_AND_K: u16 = 0x54; // BPF_ALU | BPF_AND | BPF_K
const JEQ_K: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
const JGE_K: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
const JSET_K: u16 = 0x45; // BPF_JMP | BPF_JSET | BPF_K
const RET_K: u16 = 0x06; // BPF_RET | BPF_K

/// A jump target while the program is put together.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum To {
    Next,
    Label(usize),
}

enum Item {
    Plain(Insn),
    Jump { code: u16, k: u32, t: To, f: To },
    Label(usize),
}

/// A tiny assembler: jumps name labels, resolved once the program is whole
/// (classic BPF jumps forward only, by at most 255 instructions).
#[derive(Default)]
struct Asm {
    items: Vec<Item>,
    labels: usize,
}

impl Asm {
    fn label(&mut self) -> usize {
        self.labels += 1;
        self.labels - 1
    }
    fn bind(&mut self, l: usize) {
        self.items.push(Item::Label(l));
    }
    fn ld(&mut self, k: u32) {
        self.items.push(Item::Plain(insn(LD_W_ABS, k)));
    }
    fn and(&mut self, k: u32) {
        self.items.push(Item::Plain(insn(ALU_AND_K, k)));
    }
    fn ret(&mut self, k: u32) {
        self.items.push(Item::Plain(insn(RET_K, k)));
    }
    fn jump(&mut self, code: u16, k: u32, t: To, f: To) {
        self.items.push(Item::Jump { code, k, t, f });
    }
    fn finish(self) -> Vec<Insn> {
        let mut at = vec![usize::MAX; self.labels];
        let mut pc = 0;
        for item in &self.items {
            match item {
                Item::Label(l) => at[*l] = pc,
                _ => pc += 1,
            }
        }
        let mut out = Vec::with_capacity(pc);
        for item in self.items {
            match item {
                Item::Label(_) => {}
                Item::Plain(i) => out.push(i),
                Item::Jump { code, k, t, f } => {
                    let here = out.len();
                    let off = |to: To| -> u8 {
                        match to {
                            To::Next => 0,
                            To::Label(l) => {
                                let d =
                                    at[l].checked_sub(here + 1).expect("seccomp: backward jump");
                                u8::try_from(d).expect("seccomp: jump longer than 255")
                            }
                        }
                    };
                    out.push(Insn {
                        code,
                        jt: off(t),
                        jf: off(f),
                        k,
                    });
                }
            }
        }
        out
    }
}

fn insn(code: u16, k: u32) -> Insn {
    Insn {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

/// The program for `policy` on the machine `calls` describes.
pub(crate) fn program(calls: &Calls, policy: Policy) -> Vec<Insn> {
    let deny_action = if policy.audit {
        SECCOMP_RET_LOG
    } else {
        SECCOMP_RET_ERRNO | libc::EPERM as u32
    };
    let enosys_action = if policy.audit {
        SECCOMP_RET_LOG
    } else {
        SECCOMP_RET_ERRNO | libc::ENOSYS as u32
    };
    let mut a = Asm::default();
    let deny = a.label();
    let enosys = a.label();
    let check_clone = a.label();
    let check_open = a.label();
    let check_openat = a.label();
    let check_socket = a.label();
    let check_pair = a.label();

    a.ld(DATA_ARCH);
    a.jump(JEQ_K, calls.audit_arch, To::Next, To::Label(deny));
    a.ld(DATA_NR);
    if calls.x32_bit != 0 {
        a.jump(JGE_K, calls.x32_bit, To::Label(deny), To::Next);
    }

    let mut denied: Vec<u32> = calls.always.to_vec();
    if policy.files != FileAccess::ReadWrite {
        denied.extend_from_slice(calls.path_changes);
        denied.extend_from_slice(calls.open_file_changes);
        denied.extend(calls.creat);
    }
    let opens_by_flags = match policy.files {
        FileAccess::ReadWrite => false,
        FileAccess::ReadOnly => true,
        // Without Landlock no open may pass; with it, Landlock decides by
        // path (only the process's own `/proc/self` stays readable).
        FileAccess::None => policy.landlock_files,
    };
    if policy.files != FileAccess::ReadWrite {
        if opens_by_flags {
            if !policy.landlock_files {
                // `openat2` keeps its flags behind a pointer.
                denied.push(calls.openat2);
            }
        } else {
            denied.push(calls.openat);
            denied.push(calls.openat2);
            denied.extend(calls.open);
        }
    }
    if policy.network == Network::None {
        denied.extend([calls.socket, calls.connect, calls.bind, calls.listen]);
    } else if policy.rings_connect_only {
        denied.push(calls.connect);
    }
    for nr in denied {
        a.jump(JEQ_K, nr, To::Label(deny), To::Next);
    }
    a.jump(JEQ_K, calls.clone3, To::Label(enosys), To::Next);
    a.jump(JEQ_K, calls.clone, To::Label(check_clone), To::Next);
    if opens_by_flags {
        a.jump(JEQ_K, calls.openat, To::Label(check_openat), To::Next);
        if let Some(open) = calls.open {
            a.jump(JEQ_K, open, To::Label(check_open), To::Next);
        }
    }
    if policy.network == Network::Connect {
        a.jump(JEQ_K, calls.socket, To::Label(check_socket), To::Next);
        a.jump(JEQ_K, calls.socketpair, To::Label(check_socket), To::Next);
    } else {
        a.jump(JEQ_K, calls.socketpair, To::Label(check_pair), To::Next);
    }
    a.ret(SECCOMP_RET_ALLOW);

    // clone(flags, ...): flags are the first argument on both machines.
    a.bind(check_clone);
    a.ld(data_arg(0));
    a.jump(JSET_K, CLONE_NAMESPACES, To::Label(deny), To::Next);
    a.ret(SECCOMP_RET_ALLOW);

    if opens_by_flags {
        let write = super::write_open_flags() as u32;
        a.bind(check_openat);
        a.ld(data_arg(2));
        a.jump(JSET_K, write, To::Label(deny), To::Next);
        a.ret(SECCOMP_RET_ALLOW);
        if calls.open.is_some() {
            a.bind(check_open);
            a.ld(data_arg(1));
            a.jump(JSET_K, write, To::Label(deny), To::Next);
            a.ret(SECCOMP_RET_ALLOW);
        }
    }

    if policy.network == Network::Connect {
        let ok_type = a.label();
        a.bind(check_socket);
        a.ld(data_arg(0));
        a.jump(JEQ_K, libc::AF_UNIX as u32, To::Label(ok_type), To::Next);
        a.jump(JEQ_K, libc::AF_INET as u32, To::Label(ok_type), To::Next);
        a.jump(
            JEQ_K,
            libc::AF_INET6 as u32,
            To::Label(ok_type),
            To::Label(deny),
        );
        a.bind(ok_type);
        a.ld(data_arg(1));
        a.and(SOCK_TYPE_MASK);
        let sock_ok = a.label();
        a.jump(
            JEQ_K,
            libc::SOCK_STREAM as u32,
            To::Label(sock_ok),
            To::Next,
        );
        a.jump(JEQ_K, libc::SOCK_DGRAM as u32, To::Label(sock_ok), To::Next);
        a.jump(
            JEQ_K,
            libc::SOCK_SEQPACKET as u32,
            To::Label(sock_ok),
            To::Label(deny),
        );
        a.bind(sock_ok);
        a.ret(SECCOMP_RET_ALLOW);
    } else {
        // Two Unix sockets that can send to each other and to nobody else.
        a.bind(check_pair);
        a.ld(data_arg(0));
        a.jump(JEQ_K, libc::AF_UNIX as u32, To::Next, To::Label(deny));
        a.ld(data_arg(1));
        a.and(SOCK_TYPE_MASK);
        let pair_ok = a.label();
        let (stream, packets) = (libc::SOCK_STREAM as u32, libc::SOCK_SEQPACKET as u32);
        a.jump(JEQ_K, stream, To::Label(pair_ok), To::Next);
        a.jump(JEQ_K, packets, To::Label(pair_ok), To::Label(deny));
        a.bind(pair_ok);
        a.ret(SECCOMP_RET_ALLOW);
    }

    a.bind(enosys);
    a.ret(enosys_action);
    a.bind(deny);
    a.ret(deny_action);
    a.finish()
}

/// Installs `program` on every thread of the process (`TSYNC`), after
/// setting `no_new_privs`, which an unprivileged filter needs. A thread that
/// cannot take it (another filter it has does not descend from the caller's)
/// fails the whole call, and nothing is installed.
pub(crate) fn install(program: &[Insn]) -> io::Result<()> {
    // SAFETY: plain prctl with integer arguments.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let prog = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_ptr() as *mut Insn,
    };
    // SAFETY: `prog` points at `program`, alive for the call; the kernel
    // copies it.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            SECCOMP_SET_MODE_FILTER,
            SECCOMP_FILTER_FLAG_TSYNC,
            &prog as *const libc::sock_fprog,
        )
    };
    match ret {
        0 => Ok(()),
        r if r > 0 => Err(io::Error::other(format!(
            "thread {r} of this process has a seccomp filter that does not descend from this \
             thread's, so the filter cannot be put on every thread"
        ))),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Runs `p` on a `struct seccomp_data` for the call `nr` with `args`.
    pub(crate) fn run(p: &[Insn], arch: u32, nr: u32, args: [u64; 6]) -> u32 {
        let mut data = [0u8; 64];
        data[0..4].copy_from_slice(&nr.to_ne_bytes());
        data[4..8].copy_from_slice(&arch.to_ne_bytes());
        for (i, a) in args.iter().enumerate() {
            data[16 + 8 * i..24 + 8 * i].copy_from_slice(&a.to_ne_bytes());
        }
        let mut acc = 0u32;
        let mut pc = 0usize;
        loop {
            let i = p[pc];
            pc += 1;
            match i.code {
                LD_W_ABS => {
                    let k = i.k as usize;
                    acc = u32::from_ne_bytes(data[k..k + 4].try_into().unwrap());
                }
                ALU_AND_K => acc &= i.k,
                JEQ_K => pc += if acc == i.k { i.jt } else { i.jf } as usize,
                JGE_K => pc += if acc >= i.k { i.jt } else { i.jf } as usize,
                JSET_K => pc += if acc & i.k != 0 { i.jt } else { i.jf } as usize,
                RET_K => return i.k,
                c => panic!("unexpected instruction {c:#x}"),
            }
        }
    }

    const EPERM: u32 = SECCOMP_RET_ERRNO | libc::EPERM as u32;

    fn policy(files: FileAccess, network: Network, landlock_files: bool) -> Policy {
        Policy {
            files,
            network,
            landlock_files,
            rings_connect_only: false,
            audit: false,
        }
    }

    #[test]
    fn doors_are_shut_and_the_rest_stays_open() {
        for calls in [X86_64, AARCH64] {
            let p = program(&calls, policy(FileAccess::None, Network::Connect, false));
            let r = |nr, args| run(&p, calls.audit_arch, nr, args);
            for &nr in calls.always {
                assert_eq!(r(nr, [0; 6]), EPERM, "call {nr}");
            }
            assert_eq!(r(calls.openat, [0; 6]), EPERM);
            assert_eq!(r(calls.openat2, [0; 6]), EPERM);
            // clone3 falls back to clone, whose flags are tested.
            assert_eq!(
                r(calls.clone3, [0; 6]),
                SECCOMP_RET_ERRNO | libc::ENOSYS as u32
            );
            assert_eq!(
                r(calls.clone, [0x003d_0f00, 0, 0, 0, 0, 0]),
                SECCOMP_RET_ALLOW
            );
            assert_eq!(r(calls.clone, [0x1000_0000, 0, 0, 0, 0, 0]), EPERM);
            // An ordinary call, and the io_uring calls on existing rings.
            assert_eq!(r(426, [0; 6]), SECCOMP_RET_ALLOW); // io_uring_enter
            assert_eq!(r(427, [0; 6]), SECCOMP_RET_ALLOW); // io_uring_register
            assert_eq!(r(447, [0; 6]), SECCOMP_RET_ALLOW); // memfd_secret
            assert_eq!(r(462, [0; 6]), SECCOMP_RET_ALLOW); // mseal
                                                           // Another architecture is refused.
            assert_eq!(run(&p, 0x4000_0003, 1, [0; 6]), EPERM);
        }
        let p = program(&X86_64, policy(FileAccess::None, Network::Connect, false));
        assert_eq!(run(&p, X86_64.audit_arch, 0x4000_0000 + 1, [0; 6]), EPERM);
    }

    #[test]
    fn opens_follow_their_flags_under_read_only() {
        for calls in [X86_64, AARCH64] {
            let p = program(
                &calls,
                policy(FileAccess::ReadOnly, Network::Connect, false),
            );
            let r = |nr, args| run(&p, calls.audit_arch, nr, args);
            let flags = |f: i32| [libc::AT_FDCWD as u64, 0, f as u64, 0, 0, 0];
            assert_eq!(
                r(calls.openat, flags(libc::O_RDONLY | libc::O_CLOEXEC)),
                SECCOMP_RET_ALLOW
            );
            assert_eq!(r(calls.openat, flags(libc::O_WRONLY)), EPERM);
            assert_eq!(r(calls.openat, flags(libc::O_RDWR)), EPERM);
            assert_eq!(
                r(calls.openat, flags(libc::O_RDONLY | libc::O_CREAT)),
                EPERM
            );
            assert_eq!(
                r(calls.openat, flags(libc::O_RDONLY | libc::O_TRUNC)),
                EPERM
            );
            assert_eq!(r(calls.openat2, [0; 6]), EPERM);
            if let Some(open) = calls.open {
                assert_eq!(
                    r(open, [0, libc::O_RDONLY as u64, 0, 0, 0, 0]),
                    SECCOMP_RET_ALLOW
                );
                assert_eq!(r(open, [0, libc::O_WRONLY as u64, 0, 0, 0, 0]), EPERM);
            }
            // With Landlock deciding by path, openat2 may pass.
            let p = program(&calls, policy(FileAccess::ReadOnly, Network::Connect, true));
            assert_eq!(
                run(&p, calls.audit_arch, calls.openat2, [0; 6]),
                SECCOMP_RET_ALLOW
            );
            // And under FileAccess::None, read-only opens go to Landlock.
            let p = program(&calls, policy(FileAccess::None, Network::Connect, true));
            assert_eq!(
                run(&p, calls.audit_arch, calls.openat, flags(libc::O_RDONLY)),
                SECCOMP_RET_ALLOW
            );
            assert_eq!(
                run(&p, calls.audit_arch, calls.openat, flags(libc::O_WRONLY)),
                EPERM
            );
        }
    }

    /// Also where Landlock decides on opens: it has no rule for these.
    #[test]
    fn changes_of_files_need_read_write() {
        for calls in [X86_64, AARCH64] {
            for files in [FileAccess::None, FileAccess::ReadOnly] {
                for (landlock, audit) in [(false, false), (true, false), (false, true)] {
                    let mut pol = policy(files, Network::Connect, landlock);
                    pol.audit = audit;
                    let p = program(&calls, pol);
                    let want = if audit { SECCOMP_RET_LOG } else { EPERM };
                    for &nr in calls.path_changes.iter().chain(calls.open_file_changes) {
                        let got = run(&p, calls.audit_arch, nr, [0; 6]);
                        assert_eq!(got, want, "call {nr}, {pol:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn read_write_leaves_files_alone() {
        for calls in [X86_64, AARCH64] {
            let all = policy(FileAccess::ReadWrite, Network::Connect, false);
            let p = program(&calls, all);
            let opens = [calls.openat, calls.openat2];
            let changes = calls.path_changes.iter().chain(calls.open_file_changes);
            for &nr in changes.chain(&opens).chain(&calls.open).chain(&calls.creat) {
                assert_eq!(
                    run(&p, calls.audit_arch, nr, [0; 6]),
                    SECCOMP_RET_ALLOW,
                    "{nr}"
                );
            }
        }
    }

    #[test]
    fn socket_types_are_masked_before_they_are_tested() {
        for calls in [X86_64, AARCH64] {
            let p = program(&calls, policy(FileAccess::None, Network::Connect, false));
            let sock = |family: i32, ty: i32| {
                run(
                    &p,
                    calls.audit_arch,
                    calls.socket,
                    [family as u64, ty as u64, 0, 0, 0, 0],
                )
            };
            let flags = libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
            assert_eq!(
                sock(libc::AF_INET, libc::SOCK_STREAM | flags),
                SECCOMP_RET_ALLOW
            );
            assert_eq!(
                sock(libc::AF_INET6, libc::SOCK_DGRAM | flags),
                SECCOMP_RET_ALLOW
            );
            assert_eq!(sock(libc::AF_UNIX, libc::SOCK_SEQPACKET), SECCOMP_RET_ALLOW);
            assert_eq!(sock(libc::AF_INET, libc::SOCK_RAW | flags), EPERM);
            assert_eq!(sock(libc::AF_INET, libc::SOCK_RAW), EPERM);
            assert_eq!(sock(libc::AF_PACKET, libc::SOCK_DGRAM), EPERM);
            assert_eq!(sock(libc::AF_NETLINK, libc::SOCK_RAW | flags), EPERM);
            assert_eq!(sock(libc::AF_NETLINK, libc::SOCK_DGRAM), EPERM);
            // connect, bind and listen are allowed: the sockets are limited.
            assert_eq!(
                run(&p, calls.audit_arch, calls.connect, [0; 6]),
                SECCOMP_RET_ALLOW
            );

            let p = program(&calls, policy(FileAccess::None, Network::None, false));
            for nr in [calls.socket, calls.connect, calls.bind, calls.listen] {
                assert_eq!(run(&p, calls.audit_arch, nr, [0; 6]), EPERM);
            }
        }
    }

    /// A pair of datagram sockets is a socket like any other: `sendto` on it
    /// takes an address.
    #[test]
    fn a_pair_of_sockets_is_no_way_around_the_network() {
        use libc::{c_int, AF_INET, AF_TIPC, AF_UNIX, SOCK_CLOEXEC, SOCK_NONBLOCK};
        use libc::{SOCK_DGRAM, SOCK_RAW, SOCK_RDM, SOCK_SEQPACKET, SOCK_STREAM};
        for calls in [X86_64, AARCH64] {
            let refused = |network, family: c_int, ty: c_int| {
                let p = program(&calls, policy(FileAccess::ReadWrite, network, false));
                let args = [family as u64, ty as u64, 0, 0, 0, 0];
                match run(&p, calls.audit_arch, calls.socketpair, args) {
                    EPERM => true,
                    SECCOMP_RET_ALLOW => false,
                    other => panic!("{other:#x}"),
                }
            };
            let flags = SOCK_CLOEXEC | SOCK_NONBLOCK;
            for (family, ty, none, connect) in [
                (AF_UNIX, SOCK_STREAM | flags, false, false),
                (AF_UNIX, SOCK_SEQPACKET, false, false),
                (AF_UNIX, SOCK_DGRAM | flags, true, false),
                (AF_UNIX, SOCK_RAW | flags, true, true),
                (AF_TIPC, SOCK_RDM, true, true),
                (AF_TIPC, SOCK_SEQPACKET, true, true),
                (AF_INET, SOCK_DGRAM, true, false),
            ] {
                assert_eq!(refused(Network::None, family, ty), none, "{family} {ty}");
                assert_eq!(
                    refused(Network::Connect, family, ty),
                    connect,
                    "{family} {ty}"
                );
            }
        }
    }

    #[test]
    fn audit_mode_logs_instead_of_refusing() {
        let mut pol = policy(FileAccess::None, Network::None, false);
        pol.audit = true;
        let p = program(&X86_64, pol);
        assert_eq!(run(&p, X86_64.audit_arch, 59, [0; 6]), SECCOMP_RET_LOG);
        assert_eq!(run(&p, X86_64.audit_arch, 0, [0; 6]), SECCOMP_RET_ALLOW);
    }

    /// The numbers are the ones the C library has, where it has them.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn numbers_match_the_c_library() {
        let c = X86_64;
        assert_eq!(c.openat, libc::SYS_openat as u32);
        assert_eq!(c.openat2, libc::SYS_openat2 as u32);
        assert_eq!(c.socket, libc::SYS_socket as u32);
        assert_eq!(c.socketpair, libc::SYS_socketpair as u32);
        assert_eq!(c.clone, libc::SYS_clone as u32);
        assert_eq!(c.clone3, libc::SYS_clone3 as u32);
        for (nr, sys) in [
            (59, libc::SYS_execve),
            (322, libc::SYS_execveat),
            (101, libc::SYS_ptrace),
            (310, libc::SYS_process_vm_readv),
            (425, libc::SYS_io_uring_setup),
            (272, libc::SYS_unshare),
            (321, libc::SYS_bpf),
            (442, libc::SYS_mount_setattr),
            (438, libc::SYS_pidfd_getfd),
        ] {
            assert_eq!(nr, sys as u32);
            assert!(c.always.contains(&nr));
        }
        for (nr, sys) in [
            (263, libc::SYS_unlinkat),
            (264, libc::SYS_renameat),
            (316, libc::SYS_renameat2),
            (258, libc::SYS_mkdirat),
            (280, libc::SYS_utimensat),
        ] {
            assert_eq!(nr, sys as u32);
            assert!(c.path_changes.contains(&nr));
        }
    }

    /// Calls added since Linux 5.1 have one number on every architecture.
    #[test]
    fn both_tables_refuse_the_same_new_calls() {
        let new = |calls: &[u32]| -> Vec<u32> {
            let mut new: Vec<_> = calls.iter().copied().filter(|&nr| nr >= 424).collect();
            new.sort_unstable();
            new
        };
        assert_eq!(new(X86_64.path_changes), new(AARCH64.path_changes));
        assert_eq!(new(X86_64.always), new(AARCH64.always));
    }

    /// The numbers of both tables, so that a slip in one shows on a machine
    /// of the other kind too.
    #[test]
    fn changes_of_open_files_are_named_by_number() {
        assert_eq!(X86_64.open_file_changes, [91, 93, 190, 199]);
        assert_eq!(AARCH64.open_file_changes, [52, 55, 7, 16]);
        for calls in [X86_64, AARCH64] {
            assert!(calls.path_changes.contains(&469)); // file_setattr
        }
    }

    #[test]
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn changes_of_open_files_match_the_c_library() {
        let changes = [
            libc::SYS_fchmod,
            libc::SYS_fchown,
            libc::SYS_fsetxattr,
            libc::SYS_fremovexattr,
        ];
        let named = NATIVE.unwrap().open_file_changes;
        assert_eq!(named, changes.map(|sys| sys as u32));
    }

    #[test]
    fn programs_fit_classic_bpf() {
        for calls in [X86_64, AARCH64] {
            for files in [
                FileAccess::None,
                FileAccess::ReadOnly,
                FileAccess::ReadWrite,
            ] {
                for network in [Network::None, Network::Connect] {
                    for landlock_files in [false, true] {
                        let p = program(&calls, policy(files, network, landlock_files));
                        assert!(p.len() < 4096);
                    }
                }
            }
        }
    }
}
