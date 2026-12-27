//! Every system call of Linux on x86-64 and arm64, and what the build
//! sandbox does with it. The filter in [`super::kernel`] is made from these
//! lists, for either machine on any machine, so both are tested everywhere.
//!
//! A call is let through because it is on a list that says so. One that is
//! on none is newer than this file: it gets the answer of a kernel that does
//! not have it (`ENOSYS`), which every program must be ready for, and the
//! supervisor hears of it. A list of what is forbidden cannot do that. It is
//! how `setxattr` and `utimensat` got through before there was this one.
//!
//! The numbers are those of Linux 6.18. To add a call of a newer kernel,
//! answer three questions: does it change or show anything of a file, or of
//! the machine; does Landlock have a right for that, at each of its versions;
//! and does it work on a descriptor that was opened only to read, or with
//! `O_PATH`, which Landlock does not look at?

/// A processor whose calls are known.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Machine {
    X86_64,
    Arm64,
}

impl Machine {
    /// This one, if its calls are known.
    pub fn here() -> Option<Machine> {
        if cfg!(all(target_arch = "x86_64", target_pointer_width = "64")) {
            Some(Machine::X86_64)
        } else if cfg!(target_arch = "aarch64") {
            Some(Machine::Arm64)
        } else {
            None
        }
    }

    /// `AUDIT_ARCH_*`, by which a filter tells whose numbers it is given.
    pub fn audit(self) -> u32 {
        match self {
            Machine::X86_64 => 0xc000_003e,
            Machine::Arm64 => 0xc000_00b7,
        }
    }

    /// Its calls, by number.
    pub fn calls(self) -> Vec<Row> {
        let mut rows = Vec::new();
        for (lists, decision) in [
            (PASS, Decision::Pass),
            (NEVER, Decision::Never),
            (ABSENT, Decision::Absent),
            (JUDGED, Decision::Judged),
            (BY_CODE, Decision::ByCode),
        ] {
            for entry in lists.iter().flat_map(|l| l.split(',')) {
                let mut words = entry.split_whitespace();
                let Some(name) = words.next() else { continue };
                let column = match self {
                    Machine::X86_64 => 0,
                    Machine::Arm64 => 1,
                };
                if let Some(number) = words.nth(column).and_then(|n| n.parse().ok()) {
                    rows.push(Row {
                        number,
                        name,
                        decision,
                    });
                }
            }
        }
        rows.sort_by_key(|r| r.number);
        rows
    }
}

/// A call of one machine.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Row {
    pub number: u32,
    pub name: &'static str,
    pub decision: Decision,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Decision {
    /// Goes to the kernel: it does no harm, or Landlock judges it.
    Pass,
    /// Refused (`EPERM`): no build needs it.
    Never,
    /// Not there (`ENOSYS`): programs have another way.
    Absent,
    /// The supervisor finds the file it is about ([`about`]), decides, and
    /// does it.
    Judged,
    /// Has code of its own in the filter or the supervisor: what it is
    /// about is in its arguments.
    ByCode,
}

/// Each list: the name, its number on x86-64, on arm64 (`-`: not there).
type Lists = &'static [&'static str];

const PASS: Lists = &[
    // Work on what is open. Opening it is what Landlock judged: a descriptor
    // that was opened to read can be neither written, cut short (ftruncate,
    // fallocate) nor written into from another (copy_file_range, splice).
    "read 0 63, write 1 64, readv 19 65, writev 20 66, pread64 17 67, pwrite64 18 68,
     preadv 295 69, pwritev 296 70, preadv2 327 286, pwritev2 328 287, lseek 8 62, close 3 57,
     close_range 436 436, dup 32 23, dup2 33 -, dup3 292 24, fcntl 72 25, flock 73 32,
     fsync 74 82, fdatasync 75 83, sync 162 81, syncfs 306 267, sync_file_range 277 84,
     fadvise64 221 223, readahead 187 213, ftruncate 77 46, fallocate 285 47,
     copy_file_range 326 285, sendfile 40 71, splice 275 76, tee 276 77, vmsplice 278 75,
     getdents 78 -, getdents64 217 61, pipe 22 -, pipe2 293 59, cachestat 451 451",
    // Show that a file is there, how large it is, who owns it, where a link
    // leads, what is mounted, and never what is in it. Not refused: every
    // search along a path does this, and the C library falls back from one
    // to the other. fgetxattr and flistxattr need a file that may be read:
    // they do not work with O_PATH.
    "stat 4 -, fstat 5 80, lstat 6 -, newfstatat 262 79, statx 332 291, access 21 -,
     faccessat 269 48, faccessat2 439 439, readlink 89 -, readlinkat 267 78, statfs 137 43,
     fstatfs 138 44, file_getattr 468 468, fgetxattr 193 10, flistxattr 196 13,
     statmount 457 457, listmount 458 458, chdir 80 49, fchdir 81 50, getcwd 79 17",
    // The program's own memory. migrate_pages, move_pages and process_madvise
    // can name another process, and then ask for the right to trace it, which
    // Landlock gives for processes in the same sandbox only.
    "mmap 9 222, munmap 11 215, mremap 25 216, mprotect 10 226, msync 26 227, mincore 27 232,
     madvise 28 233, process_madvise 440 440, process_mrelease 448 448, mlock 149 228,
     mlock2 325 284, mlockall 151 230, munlock 150 229, munlockall 152 231, brk 12 214,
     remap_file_pages 216 234, pkey_mprotect 329 288, pkey_alloc 330 289, pkey_free 331 290,
     mseal 462 462, map_shadow_stack 453 453, mbind 237 235, set_mempolicy 238 237,
     get_mempolicy 239 236, set_mempolicy_home_node 450 450, migrate_pages 256 238,
     move_pages 279 239, membarrier 324 283",
    // Its processes, threads and signals. Landlock keeps signals inside
    // since Linux 6.12 (the design says what holds before).
    // get_robust_list asks for the right to trace, as above.
    "exit 60 93, exit_group 231 94, wait4 61 260, waitid 247 95,
     kill 62 129, tkill 200 130, tgkill 234 131, rt_sigqueueinfo 129 138,
     rt_tgsigqueueinfo 297 240, pidfd_open 434 434, pidfd_send_signal 424 424,
     rt_sigaction 13 134, rt_sigprocmask 14 135, rt_sigreturn 15 139, rt_sigpending 127 136,
     rt_sigtimedwait 128 137, rt_sigsuspend 130 133, sigaltstack 131 132,
     restart_syscall 219 128, pause 34 -, signalfd 282 -, signalfd4 289 74,
     set_tid_address 218 96, set_robust_list 273 99, get_robust_list 274 100, rseq 334 293,
     futex 202 98, futex_waitv 449 449, futex_wake 454 454, futex_wait 455 455,
     futex_requeue 456 456",
    // Who it is, and settings of its own that go with it. The user and the
    // group can only become less: no program gains rights in here.
    "getpid 39 172, getppid 110 173, gettid 186 178, getpgid 121 155, setpgid 109 154,
     getpgrp 111 -, getsid 124 156, setsid 112 157, getuid 102 174, geteuid 107 175,
     getgid 104 176, getegid 108 177, getresuid 118 148, getresgid 120 150, getgroups 115 158,
     setuid 105 146, setgid 106 144, setreuid 113 145, setregid 114 143, setresuid 117 147,
     setresgid 119 149, setfsuid 122 151, setfsgid 123 152, setgroups 116 159, capget 125 90,
     capset 126 91, umask 95 166, uname 63 160, sysinfo 99 179, getrusage 98 165, times 100 153,
     personality 135 92, arch_prctl 158 -, modify_ldt 154 -, set_thread_area 205 -,
     get_thread_area 211 -, getcpu 309 168, getrandom 318 278",
    // How it is scheduled and limited: looking. Setting is judged by whose
    // process it is.
    "sched_yield 24 124, sched_getparam 143 121, sched_getscheduler 145 120,
     sched_getattr 315 275, sched_getaffinity 204 123, sched_get_priority_max 146 125,
     sched_get_priority_min 147 126, sched_rr_get_interval 148 127, getpriority 140 141,
     ioprio_get 252 31, getrlimit 97 163, setrlimit 160 164",
    // Time: looking and waiting. The clock is set by none of these.
    "time 201 -, gettimeofday 96 169, clock_gettime 228 113, clock_getres 229 114,
     clock_nanosleep 230 115, nanosleep 35 101, alarm 37 -, getitimer 36 102, setitimer 38 103,
     timer_create 222 107, timer_settime 223 110, timer_gettime 224 108,
     timer_getoverrun 225 109, timer_delete 226 111, timerfd_create 283 85,
     timerfd_settime 286 86, timerfd_gettime 287 87",
    // Waiting for descriptors. io_submit reads and writes what is open and,
    // unlike io_uring, opens nothing. inotify has nothing to say: there is
    // no way to add a file to it.
    "poll 7 -, ppoll 271 73, select 23 -, pselect6 270 72, epoll_create 213 -,
     epoll_create1 291 20, epoll_ctl 233 21, epoll_wait 232 -, epoll_pwait 281 22,
     epoll_pwait2 441 441, eventfd 284 -, eventfd2 290 19, io_setup 206 0, io_destroy 207 1,
     io_getevents 208 4, io_pgetevents 333 292, io_submit 209 2, io_cancel 210 3,
     inotify_init 253 -, inotify_init1 294 26, inotify_rm_watch 255 28",
    // The two sorts of socket that there can be, neither with an address.
    "accept 43 202, accept4 288 242, listen 50 201, sendto 44 206, sendmsg 46 211,
     sendmmsg 307 269, recvfrom 45 207, recvmsg 47 212, recvmmsg 299 243, shutdown 48 210,
     getsockname 51 204, getpeername 52 205, getsockopt 55 209, setsockopt 54 208",
    // A sandbox in the sandbox only takes more away. The last two are for
    // the kernel's own trampolines, under a program that is being traced.
    "seccomp 317 277, landlock_create_ruleset 444 444, landlock_add_rule 445 445,
     landlock_restrict_self 446 446, lsm_get_self_attr 459 459, lsm_list_modules 461 461,
     uretprobe 335 -, uprobe 336 -",
];

const NEVER: Lists = &[
    // Other processes and their descriptors.
    "ptrace 101 117, pidfd_getfd 438 438, kcmp 312 272",
    // What the user's programs share by a number or by a name that is not a
    // path. All of the calls, and not only those that find such a thing: the
    // numbers are small, so msgrcv and semctl can guess them.
    "shmget 29 194, shmat 30 196, shmctl 31 195, shmdt 67 197, semget 64 190, semop 65 193,
     semtimedop 220 192, semctl 66 191, msgget 68 186, msgsnd 69 189, msgrcv 70 188,
     msgctl 71 187, mq_open 240 180, mq_unlink 241 181, mq_timedsend 242 182,
     mq_timedreceive 243 183, mq_notify 244 184, mq_getsetattr 245 185",
    // A ring opens files and sockets, and changes attributes, without a
    // system call that a filter sees. The others are programs and pages that
    // the kernel runs or fills in.
    "io_uring_setup 425 425, io_uring_enter 426 426, io_uring_register 427 427, bpf 321 280,
     perf_event_open 298 241, userfaultfd 323 282, memfd_secret 447 447",
    // Keyrings.
    "keyctl 250 219, add_key 248 217, request_key 249 218",
    // Another view of the files than the rules were made for. mount_setattr
    // and open_tree_attr also change whose the files are and whether they
    // may be written.
    "mount 165 40, umount2 166 39, pivot_root 155 41, chroot 161 51, unshare 272 97,
     setns 308 268, open_tree 428 428, open_tree_attr 467 467, move_mount 429 429,
     fsopen 430 430, fsconfig 431 431, fsmount 432 432, fspick 433 433, mount_setattr 442 442",
    // Files by something else than a path, what others do with files (which
    // names the files in a directory that may not be listed), and what is
    // stored for the whole file system.
    "fanotify_init 300 262, fanotify_mark 301 263, inotify_add_watch 254 27,
     name_to_handle_at 303 264, open_by_handle_at 304 265, quotactl 179 60, quotactl_fd 443 443,
     lsm_set_self_attr 460 460",
    // The kernel's administration, for a build that runs as root.
    "init_module 175 105, finit_module 313 273, delete_module 176 106, kexec_load 246 104,
     kexec_file_load 320 294, reboot 169 142, swapon 167 224, swapoff 168 225, syslog 103 116,
     acct 163 89, vhangup 153 58, iopl 172 -, ioperm 173 -, settimeofday 164 170,
     clock_settime 227 112, adjtimex 159 171, clock_adjtime 305 266, sethostname 170 161,
     setdomainname 171 162",
];

const ABSENT: Lists = &[
    // Its flags sit behind a pointer; the C library falls back to clone.
    "clone3 435 435",
    // Long gone from the kernel, or used by nothing for as long.
    "uselib 134 -, ustat 136 -, sysfs 139 -, _sysctl 156 -, create_module 174 -,
     get_kernel_syms 177 -, query_module 178 -, nfsservctl 180 42, getpmsg 181 -,
     putpmsg 182 -, afs_syscall 183 -, tuxcall 184 -, security 185 -, vserver 236 -,
     lookup_dcookie 212 18, epoll_ctl_old 214 -, epoll_wait_old 215 -",
];

/// What a file is besides its contents. Landlock has no right for any of it,
/// but for the length since its third version (Linux 6.2). Those that take a
/// descriptor work on one that was opened to read. The supervisor holds the
/// file, judges it by where it is, and makes the call itself, so that no
/// other thread can put another file in its place after the judgement.
const JUDGED: Lists = &[
    "chmod 90 -, fchmod 91 52, fchmodat 268 53, fchmodat2 452 452",
    "chown 92 -, fchown 93 55, lchown 94 -, fchownat 260 54",
    "utime 132 -, utimes 235 -, futimesat 261 -, utimensat 280 88",
    "setxattr 188 5, lsetxattr 189 6, fsetxattr 190 7, setxattrat 463 463, removexattr 197 14,
     lremovexattr 198 15, fremovexattr 199 16, removexattrat 466 466",
    "file_setattr 469 469",
    "truncate 76 45",
    "getxattr 191 8, lgetxattr 192 9, getxattrat 464 464, listxattr 194 11, llistxattr 195 12,
     listxattrat 465 465",
];

const BY_CODE: Lists = &[
    // Landlock judges these; the supervisor writes down what it refuses.
    "open 2 -, openat 257 56, openat2 437 437, creat 85 -, execve 59 221, execveat 322 281",
    // Names in directories, the same way: rights of Landlock since its first
    // version (which refuses links and renames between directories altogether,
    // so it is of no use here).
    "rename 82 -, renameat 264 38, renameat2 316 276, mkdir 83 -, mkdirat 258 34, rmdir 84 -,
     link 86 -, linkat 265 37, unlink 87 -, unlinkat 263 35, symlink 88 -, symlinkat 266 36,
     mknod 133 -, mknodat 259 33",
    // The network, and a file that is in no directory.
    "socket 41 198, connect 42 203, bind 49 200, socketpair 53 199, memfd_create 319 279",
    // Namespaces are flags of clone; a device or a file system does what an
    // ioctl's number says; prctl can hide the program from the supervisor.
    "clone 56 220, ioctl 16 29, prctl 157 167",
    // Let through while the program runs, and not when it has ended and what
    // it left is being stopped.
    "fork 57 -, vfork 58 -",
    // The supervisor's own way to read a path, and to give back what a call
    // has found: refused in the inner layer.
    "process_vm_readv 310 270, process_vm_writev 311 271",
    // Of its own processes only, and limits only of the one that asks: with a
    // limit on processor time set from in here, a program of the user's is
    // stopped as if by a signal.
    "prlimit64 302 261, setpriority 141 140, ioprio_set 251 30, sched_setparam 142 118,
     sched_setscheduler 144 119, sched_setattr 314 274, sched_setaffinity 203 122",
];

/// What a judged call does to a file, or wants to know of it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum What {
    Mode,
    Owner,
    Times,
    /// Extended attributes. Access lists are among them, so this is another
    /// way to change a mode.
    Attributes,
    /// The file system's own marks: immutable, append only, a project.
    Flags,
    Length,
    /// The names and the values of extended attributes.
    ReadAttributes,
}

/// What a call does to a name in a directory.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Naming {
    /// A new directory.
    Directory,
    /// A link, a pipe, the second name of a file.
    Make,
    /// The new name of a file, which may be another one's until then.
    Put,
    Remove,
    /// The old name of a file that gets another one.
    Rename,
    /// The old name of a file that gets a second one.
    Link,
}

/// Which arguments of a call are names that it makes or removes: the
/// directory, if one is given, and the path.
pub fn names(name: &str) -> &'static [(Naming, Option<usize>, usize)] {
    use Naming::*;
    match name {
        "mkdir" => &[(Directory, None, 0)],
        "mkdirat" => &[(Directory, Some(0), 1)],
        "mknod" => &[(Make, None, 0)],
        "mknodat" => &[(Make, Some(0), 1)],
        "symlink" => &[(Make, None, 1)],
        "symlinkat" => &[(Make, Some(1), 2)],
        "rmdir" | "unlink" => &[(Remove, None, 0)],
        "unlinkat" => &[(Remove, Some(0), 1)],
        "rename" => &[(Rename, None, 0), (Put, None, 1)],
        "renameat" | "renameat2" => &[(Rename, Some(0), 1), (Put, Some(2), 3)],
        "link" => &[(Link, None, 0), (Make, None, 1)],
        "linkat" => &[(Link, Some(0), 1), (Make, Some(2), 3)],
        _ => &[],
    }
}

/// Which arguments of a call say what file it is about.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum At {
    /// A path.
    Path(usize),
    /// A path whose last part is not followed when it is a link.
    Link(usize),
    /// A directory, a path from there, and the argument with `AT_*` flags.
    In(usize, usize, Option<usize>),
    /// A descriptor.
    Open(usize),
}

/// What a judged call is about.
pub fn about(name: &str) -> Option<(What, At)> {
    use {At::*, What::*};
    Some(match name {
        "chmod" => (Mode, Path(0)),
        "fchmod" => (Mode, Open(0)),
        "fchmodat" => (Mode, In(0, 1, None)),
        "fchmodat2" => (Mode, In(0, 1, Some(3))),
        "chown" => (Owner, Path(0)),
        "fchown" => (Owner, Open(0)),
        "lchown" => (Owner, Link(0)),
        "fchownat" => (Owner, In(0, 1, Some(4))),
        "utime" | "utimes" => (Times, Path(0)),
        "futimesat" => (Times, In(0, 1, None)),
        "utimensat" => (Times, In(0, 1, Some(3))),
        "setxattr" | "removexattr" => (Attributes, Path(0)),
        "lsetxattr" | "lremovexattr" => (Attributes, Link(0)),
        "fsetxattr" | "fremovexattr" => (Attributes, Open(0)),
        "setxattrat" | "removexattrat" => (Attributes, In(0, 1, Some(2))),
        "file_setattr" => (Flags, In(0, 1, Some(4))),
        "truncate" => (Length, Path(0)),
        "getxattr" | "listxattr" => (ReadAttributes, Path(0)),
        "lgetxattr" | "llistxattr" => (ReadAttributes, Link(0)),
        "getxattrat" | "listxattrat" => (ReadAttributes, In(0, 1, Some(2))),
        _ => return None,
    })
}

/// The requests that `ioctl` may make, the same on both machines. Every file
/// system and every device has its own, and many change something through a
/// descriptor that was opened to read (a snapshot on btrfs, fs-verity, the
/// marks of a file), or through any socket (a network interface), so these
/// too are the ones that are let through and not the ones that are refused.
pub const REQUESTS: &[u32] = &[
    // A terminal, for its size, its settings and its foreground job. Not to
    // type into it (TIOCSTI, TIOCLINUX).
    0x5401,      // TCGETS
    0x5402,      // TCSETS
    0x5403,      // TCSETSW
    0x5404,      // TCSETSF
    0x5409,      // TCSBRK
    0x540a,      // TCXONC
    0x540b,      // TCFLSH
    0x540f,      // TIOCGPGRP
    0x5410,      // TIOCSPGRP
    0x5411,      // TIOCOUTQ
    0x5413,      // TIOCGWINSZ
    0x5425,      // TCSBRKP
    0x5429,      // TIOCGSID
    0x802c_542a, // TCGETS2
    0x402c_542b, // TCSETS2
    0x402c_542c, // TCSETSW2
    0x402c_542d, // TCSETSF2
    // Any descriptor.
    0x541b, // FIONREAD
    0x5421, // FIONBIO
    0x5450, // FIONCLEX
    0x5451, // FIOCLEX
    0x5452, // FIOASYNC
    // A file: looking, and a copy that shares its blocks, into a file that is
    // open to write.
    0x2,         // FIGETBSZ
    0xc020_660b, // FS_IOC_FIEMAP
    0x8008_6601, // FS_IOC_GETFLAGS
    0x8008_7601, // FS_IOC_GETVERSION
    0x801c_581f, // FS_IOC_FSGETXATTR
    0x4004_9409, // FICLONE
    0x4020_940d, // FICLONERANGE
];

/// The requests that set a file's marks (`chattr`): judged as
/// [`What::Flags`] of the descriptor. FS_IOC_SETFLAGS and FS_IOC_FSSETXATTR.
pub const SET_FLAGS: &[u32; 2] = &[0x4008_6602, 0x401c_5820];

/// The requests that type into the user's terminal: TIOCSTI and TIOCLINUX.
pub const TYPING: &[u32] = &[0x5412, 0x541c];

#[cfg(test)]
mod tests {
    use super::*;

    /// The newest number that this file has a decision for.
    const NEWEST: u32 = 469;

    /// Nothing is left out and nothing is there twice: a call that no list
    /// names would be refused to honest programs, and one on two lists would
    /// get whichever answer comes first.
    #[test]
    fn every_number_up_to_the_newest_has_one_decision() {
        for (machine, ranges) in [
            (Machine::X86_64, [0..=336, 424..=NEWEST]),
            // 244 to 259 are for the calls of one processor, and arm64 has
            // none.
            (Machine::Arm64, [0..=294, 424..=NEWEST]),
        ] {
            let rows = machine.calls();
            for w in rows.windows(2) {
                assert!(w[0].number < w[1].number, "{machine:?}: {w:?}");
            }
            for r in &rows {
                assert!(ranges.iter().any(|x| x.contains(&r.number)), "{r:?}");
                let twice = rows.iter().filter(|o| o.name == r.name).count();
                assert_eq!(twice, 1, "{machine:?}: {}", r.name);
            }
            let without: Vec<u32> = ranges
                .into_iter()
                .flatten()
                .filter(|n| rows.binary_search_by_key(n, |r| r.number).is_err())
                .collect();
            let gap: Vec<u32> = match machine {
                Machine::X86_64 => vec![],
                Machine::Arm64 => (244..=259).collect(),
            };
            assert_eq!(without, gap, "{machine:?}");
        }
    }

    /// The numbers are typed in: held against the C library's for the
    /// machine that runs the test, one from each part of the lists.
    #[test]
    fn the_numbers_are_the_kernels() {
        let Some(machine) = Machine::here() else {
            return;
        };
        let rows = machine.calls();
        for (name, number) in [
            ("read", libc::SYS_read),
            ("statx", libc::SYS_statx),
            ("renameat2", libc::SYS_renameat2),
            ("munmap", libc::SYS_munmap),
            ("tgkill", libc::SYS_tgkill),
            ("setsid", libc::SYS_setsid),
            ("getrandom", libc::SYS_getrandom),
            ("epoll_ctl", libc::SYS_epoll_ctl),
            ("sendmsg", libc::SYS_sendmsg),
            ("seccomp", libc::SYS_seccomp),
            ("ptrace", libc::SYS_ptrace),
            ("shmctl", libc::SYS_shmctl),
            ("msgrcv", libc::SYS_msgrcv),
            ("mq_unlink", libc::SYS_mq_unlink),
            ("io_uring_setup", libc::SYS_io_uring_setup),
            ("keyctl", libc::SYS_keyctl),
            ("mount", libc::SYS_mount),
            ("chroot", libc::SYS_chroot),
            ("open_by_handle_at", libc::SYS_open_by_handle_at),
            ("adjtimex", libc::SYS_adjtimex),
            ("clone3", libc::SYS_clone3),
            ("fchmod", libc::SYS_fchmod),
            ("fchmodat", libc::SYS_fchmodat),
            ("fchmodat2", 452),
            ("fchown", libc::SYS_fchown),
            ("fchownat", libc::SYS_fchownat),
            ("utimensat", libc::SYS_utimensat),
            ("setxattr", libc::SYS_setxattr),
            ("lsetxattr", libc::SYS_lsetxattr),
            ("fsetxattr", libc::SYS_fsetxattr),
            ("removexattr", libc::SYS_removexattr),
            ("lremovexattr", libc::SYS_lremovexattr),
            ("fremovexattr", libc::SYS_fremovexattr),
            ("getxattr", libc::SYS_getxattr),
            ("lgetxattr", libc::SYS_lgetxattr),
            ("listxattr", libc::SYS_listxattr),
            ("llistxattr", libc::SYS_llistxattr),
            ("truncate", libc::SYS_truncate),
            ("inotify_add_watch", libc::SYS_inotify_add_watch),
            ("openat", libc::SYS_openat),
            ("openat2", libc::SYS_openat2),
            ("execve", libc::SYS_execve),
            ("execveat", libc::SYS_execveat),
            ("socket", libc::SYS_socket),
            ("connect", libc::SYS_connect),
            ("bind", libc::SYS_bind),
            ("socketpair", libc::SYS_socketpair),
            ("memfd_create", libc::SYS_memfd_create),
            ("clone", libc::SYS_clone),
            ("ioctl", libc::SYS_ioctl),
            ("prctl", libc::SYS_prctl),
            ("process_vm_readv", libc::SYS_process_vm_readv),
            ("prlimit64", libc::SYS_prlimit64),
            ("setpriority", libc::SYS_setpriority),
            ("ioprio_set", libc::SYS_ioprio_set),
            ("sched_setparam", libc::SYS_sched_setparam),
            ("sched_setscheduler", libc::SYS_sched_setscheduler),
            ("sched_setattr", libc::SYS_sched_setattr),
            ("sched_setaffinity", libc::SYS_sched_setaffinity),
        ] {
            let row = rows.iter().find(|r| r.name == name).unwrap();
            assert_eq!(libc::c_long::from(row.number), number, "{name}");
        }
    }

    /// The same for arm64 on a machine that is not one: what is not simply
    /// let through, in the order of the kernel's `asm-generic/unistd.h`.
    #[test]
    fn the_numbers_of_arm64_are_the_kernels() {
        let rows = Machine::Arm64.calls();
        let names = |from: u32, to: u32| -> String {
            let some = rows.iter().filter(|r| (from..=to).contains(&r.number));
            some.map(|r| r.name).collect::<Vec<_>>().join(" ")
        };
        for (from, to, want) in [
            (
                5,
                16,
                "setxattr lsetxattr fsetxattr getxattr lgetxattr fgetxattr listxattr llistxattr \
                 flistxattr removexattr lremovexattr fremovexattr",
            ),
            (
                27,
                30,
                "inotify_add_watch inotify_rm_watch ioctl ioprio_set",
            ),
            (39, 41, "umount2 mount pivot_root"),
            (45, 46, "truncate ftruncate"),
            (
                51,
                57,
                "chroot fchmod fchmodat fchownat fchown openat close",
            ),
            (60, 60, "quotactl"),
            (88, 89, "utimensat acct"),
            (97, 97, "unshare"),
            (104, 106, "kexec_load init_module delete_module"),
            (112, 112, "clock_settime"),
            (116, 119, "syslog ptrace sched_setparam sched_setscheduler"),
            (122, 122, "sched_setaffinity"),
            (140, 142, "setpriority getpriority reboot"),
            (161, 162, "sethostname setdomainname"),
            (167, 167, "prctl"),
            (170, 171, "settimeofday adjtimex"),
            (
                180,
                200,
                "mq_open mq_unlink mq_timedsend mq_timedreceive mq_notify mq_getsetattr msgget \
                 msgctl msgrcv msgsnd semget semctl semtimedop semop shmget shmctl shmat shmdt \
                 socket socketpair bind",
            ),
            (203, 203, "connect"),
            (217, 221, "add_key request_key keyctl clone execve"),
            (224, 225, "swapon swapoff"),
            (
                261,
                274,
                "prlimit64 fanotify_init fanotify_mark name_to_handle_at open_by_handle_at \
                 clock_adjtime syncfs setns sendmmsg process_vm_readv process_vm_writev kcmp \
                 finit_module sched_setattr",
            ),
            (
                277,
                282,
                "seccomp getrandom memfd_create bpf execveat userfaultfd",
            ),
            (294, 294, "kexec_file_load"),
        ] {
            assert_eq!(names(from, to), want, "{from} to {to}");
        }
        assert_eq!(names(241, 241), "perf_event_open");
    }

    /// From 424 on Linux gives a call one number on every machine.
    #[test]
    fn newer_calls_have_one_number() {
        let of = |m: Machine| -> Vec<Row> {
            m.calls().into_iter().filter(|r| r.number >= 424).collect()
        };
        assert_eq!(of(Machine::X86_64), of(Machine::Arm64));
        assert_eq!(of(Machine::Arm64).len(), (NEWEST - 424 + 1) as usize);
    }

    #[test]
    fn each_judged_call_says_what_it_is_about() {
        for r in Machine::X86_64.calls() {
            let judged = r.decision == Decision::Judged;
            assert_eq!(about(r.name).is_some(), judged, "{}", r.name);
        }
    }

    /// Whatever changes a file's mode, owner, times or attributes is judged,
    /// on both machines: the calls whose names say so, whichever list they
    /// were put on.
    #[test]
    fn nothing_that_changes_a_file_by_its_name_is_let_through() {
        for r in [Machine::X86_64.calls(), Machine::Arm64.calls()].concat() {
            let changes = ["chmod", "chown", "utime", "setattr", "truncate"]
                .iter()
                .any(|w| r.name.contains(w))
                || r.name.contains("xattr");
            // Set what belongs to the call's own process, a queue, or a
            // file that is open to be written or read.
            let other = [
                "ftruncate",
                "fgetxattr",
                "flistxattr",
                "sched_setattr",
                "mount_setattr",
                "mq_getsetattr",
            ];
            if changes && !other.contains(&r.name) {
                assert_eq!(r.decision, Decision::Judged, "{}", r.name);
            }
        }
    }
}
