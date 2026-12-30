//! A cargo that `giong dev` can stop at once with everything it started
//! (rustc, a build script, the linker), and that never outlives `giong dev`:
//! the warm builds (src/cmd/warm.rs), and a build given up for a newer save
//! (src/build.rs).

use std::ffi::OsStr;
#[cfg(unix)]
use std::ffi::OsString;
use std::io::Write as _;
use std::process::{Child, Command as Process, Stdio};
use std::sync::{Mutex, MutexGuard};

/// While it is held, no other thread starts a program ([`start`]).
///
/// What a program is to have of this process alone, another one that is started
/// just then gets too: a listening socket that is handed down and, off Linux,
/// where a pipe is made first and kept from programs after, each end of the
/// pipes of that start. `Command::spawn` may wait until one of them is closed
/// (after a `pre_exec`), so for as long as that other program runs.
pub(crate) fn starts_alone() -> MutexGuard<'static, ()> {
    static STARTS: Mutex<()> = Mutex::new(());
    STARTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// `cmd.spawn()`, one at a time ([`starts_alone`]).
pub(crate) fn start(cmd: &mut Process) -> std::io::Result<Child> {
    let _alone = starts_alone();
    cmd.spawn()
}

/// How a leashed command competes for the processor.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Priority {
    Normal,
    /// The lowest there is.
    Lowest,
}

/// What [`leashed`] has `sh` run before the command. The command's standard
/// input is a pipe whose other end only the runner holds, and a process of
/// the command's group reads it: when the runner goes, however it goes, the
/// read ends and the whole group is killed. A line there lets go instead
/// ([`let_go`]). That process holds none of the command's output open, and
/// the command itself reads nothing. `$0` is the priority.
#[cfg(unix)]
const LEASH: &str = r#"exec 3<&0 </dev/null
(read -r _ <&3 || kill -KILL 0) >/dev/null 2>&1 &
exec 3<&-
[ "$0" = lowest ] && command -v nice >/dev/null 2>&1 && exec nice -n 19 "$@"
exec "$@"
"#;

/// The command that runs `program` in a process group of its own, so that
/// [`kill_tree`] stops all of it with one signal to the group and no signal
/// reaches the runner's group.
///
/// On Unix the group is on a leash ([`LEASH`]): outside the runner's group,
/// Ctrl-C in the terminal no longer reaches the command, so it ends when the
/// runner's end of its standard input closes (the runner exits, or drops the
/// [`Child`]).
///
/// The command may write to the terminal, but a group that is not the
/// terminal's may not read there: the kernel stops all of it, and it waits for
/// good ([`stopped_to_ask`]). So this is for what seldom has to ask a person.
pub(crate) fn leashed(program: &OsStr, priority: Priority) -> Process {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut cmd = on_leash(program, priority);
        cmd.process_group(0);
        cmd
    }
    #[cfg(not(unix))]
    {
        let mut cmd = Process::new(program);
        cmd.stdin(Stdio::null());
        #[cfg(windows)]
        if priority == Priority::Lowest {
            use std::os::windows::process::CommandExt;
            // Its children (rustc) get the same class.
            const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
            cmd.creation_flags(BELOW_NORMAL_PRIORITY_CLASS);
        }
        cmd
    }
}

/// [`leashed`] for what may have to ask a person for something and must not:
/// the group has a session of its own, and with it no terminal. git, which
/// would wait there for a password, says that it cannot ask, and ends.
///
/// Only at the normal priority: Linux can share the processor out by session
/// first (`sched_autogroup_enabled`), and a priority counts only among those of
/// one session.
pub(crate) fn leashed_apart(program: &OsStr) -> Process {
    #[cfg(unix)]
    {
        let mut cmd = on_leash(program, Priority::Normal);
        crate::unixproc::in_own_session(&mut cmd);
        cmd
    }
    #[cfg(not(unix))]
    leashed(program, Priority::Normal)
}

/// `program` on a leash ([`LEASH`]), for a group that the caller gives it.
#[cfg(unix)]
fn on_leash(program: &OsStr, priority: Priority) -> Process {
    let name = match priority {
        Priority::Normal => "normal",
        Priority::Lowest => "lowest",
    };
    let mut cmd = Process::new("sh");
    cmd.args(["-c", LEASH, name]);
    let lost = lost_in_a_shell(std::env::vars_os());
    // `env` would take such a path for one more variable.
    let is_path = !program.as_encoded_bytes().contains(&b'=');
    if !lost.is_empty() && is_path {
        cmd.arg("env").args(lost);
    }
    cmd.arg(program).stdin(Stdio::piped());
    cmd
}

/// Whether the group that `child` leads ([`leashed`]) was stopped by the kernel
/// because something in it asks a person at the terminal (or writes there
/// after `stty tostop`): it goes on only in the terminal's group.
pub(crate) fn stopped_to_ask(child: &Child) -> bool {
    #[cfg(unix)]
    {
        crate::unixproc::stopped_by_the_terminal(child.id())
    }
    #[cfg(not(unix))]
    {
        let _ = child;
        false
    }
}

/// Those of `vars` that builds go by and `sh` does not pass on, as it cannot
/// use their names: `CC_x86_64-unknown-linux-gnu`, `CFLAGS_thumbv7m-none-eabi`.
/// Each as `name=value`, for `env`. Only what is for one target, as compiler
/// settings are, and looks like no secret: a command's arguments can be read by
/// every user of the machine, and other names of this kind hold secrets
/// (`npm_config_//registry.npmjs.org/:_authToken`, `TF_VAR_db-login`).
#[cfg(unix)]
fn lost_in_a_shell(vars: impl Iterator<Item = (OsString, OsString)>) -> Vec<OsString> {
    /// How the names of targets begin.
    const PROCESSORS: &[&str] = &[
        "aarch64",
        "amdgcn",
        "arm",
        "avr",
        "bpf",
        "csky",
        "hexagon",
        "i386",
        "i586",
        "i686",
        "loongarch",
        "m68k",
        "mips",
        "msp430",
        "nvptx",
        "powerpc",
        "riscv",
        "s390x",
        "sparc",
        "thumb",
        "wasm",
        "x86",
        "xtensa",
    ];
    let of_a_target = |name: &OsString, value: &OsString| {
        let name = name.to_str().unwrap_or_default();
        let at = name.find(|c: char| c.is_ascii_lowercase());
        let (what, target) = name.split_at(at.unwrap_or(0));
        let upper = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_';
        what.starts_with(|c: char| c.is_ascii_uppercase())
            && what.ends_with('_')
            && what.chars().all(upper)
            && PROCESSORS.iter().any(|p| target.starts_with(p))
            && target.contains('-')
            && target
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c))
            && !["TOKEN", "SECRET", "PASS", "PWD", "AUTH", "CRED", "KEY"]
                .iter()
                .any(|w| what.contains(w))
            && !crate::buildbox::secrets::is_secret(name, &value.to_string_lossy())
    };
    vars.filter(|(name, value)| of_a_target(name, value))
        .map(|(mut name, value)| {
            name.push("=");
            name.push(value);
            name
        })
        .collect()
}

/// The command that `child` leads has ended by itself: what it may have left
/// running in its group (a compiler cache's server) is not killed.
pub(crate) fn let_go(child: &mut Child) {
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"\n");
    }
}

/// Stops `child` and every process under it (cargo, rustc, a build script,
/// the linker), and reaps it.
///
/// On Unix `child` leads a process group ([`leashed`]), and the group is
/// killed, with no process stopped first. Stopping the tree, to walk it by
/// parent, is what this did before, inside the runner's own group, and it
/// could end the runner: a group that the kernel finds orphaned while it
/// has a stopped member gets SIGHUP, every process of it. On macOS the
/// kernel can find that when a process whose parent was just killed exits,
/// and a test process that stopped and killed such a tree died of SIGHUP.
pub(crate) fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let group = child.id();
        let _ = crate::unixproc::kill_group(group);
        let _ = child.kill();
        let _ = child.wait();
        // Off Linux, a process forked while the signal went to the group
        // can miss it (on Linux a fork with a fatal signal pending fails):
        // again until the group is empty, a few times at most.
        #[cfg(not(target_os = "linux"))]
        for _ in 0..10 {
            if !crate::unixproc::kill_group(group) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = Process::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// [`kill_tree`] for a `child` in the runner's own group, where it can ask for
/// a password at the terminal: the group may hold more than the runner, such
/// as another program of the script that started it, so each process under
/// `child` is ended by itself. Missed are one whose parent had ended before
/// and, off Linux, one that is started between the look and the signal: a git
/// among them goes on asking at the terminal. A SIGKILL that ends the runner
/// just then leaves them stopped, on Linux.
///
/// They are asked to end first: who asks for a password has switched off what
/// shows the letters typed, and switches it on again when asked.
pub(crate) fn kill_family(child: &mut Child) {
    #[cfg(unix)]
    {
        use std::time::{Duration, Instant};
        #[cfg(target_os = "linux")]
        let family = stopped_family(child.id(), true);
        #[cfg(not(target_os = "linux"))]
        let family = descendants(child.id());
        // First the one that starts the others.
        crate::unixproc::terminate(child.id());
        for pid in &family {
            crate::unixproc::terminate(*pid);
        }
        #[cfg(target_os = "linux")]
        for pid in std::iter::once(&child.id()).chain(&family) {
            crate::unixproc::go_on(*pid);
        }
        let until = Instant::now() + Duration::from_millis(500);
        while Instant::now() < until
            && (matches!(child.try_wait(), Ok(None)) || family.iter().any(|pid| runs(*pid)))
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Who did not end when asked may have started others meanwhile.
        #[cfg(target_os = "linux")]
        let family = {
            let root = matches!(child.try_wait(), Ok(None)).then_some(child.id());
            let left = family.into_iter().filter(|pid| runs(*pid));
            let left: Vec<u32> = root.into_iter().chain(left).collect();
            let under: Vec<u32> = left
                .iter()
                .flat_map(|pid| stopped_family(*pid, false))
                .collect();
            [left, under].concat()
        };
        let _ = child.kill();
        for pid in family {
            crate::unixproc::kill(pid);
        }
        let _ = child.wait();
    }
    #[cfg(not(unix))]
    kill_tree(child);
}

/// Every process under `root`, each stopped, and `root` too, until a signal
/// ends it: a process that is stopped starts no other, so none is missed. One
/// that cannot stop now, as it waits for a disk, holds this up for 100 ms.
///
/// With `to_ask`, each is where a SIGTERM ends it as soon as it goes on. The C
/// library holds every signal off while it starts a process, but for the one
/// that stops: stopped just before that, a process would start one more, which
/// nobody has seen, and end then. So it goes on until it is past that. One
/// that always holds SIGTERM off costs the 100 ms, too.
///
/// Only on Linux: elsewhere the kernel may end the whole group for having a
/// stopped member ([`kill_tree`]). Here it does so only as a process ends whose
/// parent is of another group.
#[cfg(target_os = "linux")]
fn stopped_family(root: u32, to_ask: bool) -> Vec<u32> {
    // Counted, as on a busy machine time passes in which none of them runs.
    let mut waits = 500;
    let wait = |waits: &mut u32| {
        std::thread::sleep(std::time::Duration::from_micros(200));
        *waits = waits.saturating_sub(1);
    };
    let mut family = Vec::new();
    let mut new = vec![root];
    while !new.is_empty() {
        let mut to_stop = new.clone();
        loop {
            for pid in &to_stop {
                crate::unixproc::stop(*pid);
            }
            while waits > 0 && to_stop.iter().any(|pid| goes_on(*pid)) {
                wait(&mut waits);
            }
            to_stop.retain(|pid| to_ask && holds_sigterm_off(*pid));
            if waits == 0 || to_stop.is_empty() {
                break;
            }
            for pid in &to_stop {
                crate::unixproc::go_on(*pid);
            }
            wait(&mut waits);
        }
        family.append(&mut new);
        new = descendants(root);
        new.retain(|pid| !family.contains(pid));
    }
    family.swap_remove(0);
    family
}

/// Whether a thread of process `pid` is neither stopped nor at its end.
#[cfg(target_os = "linux")]
fn goes_on(pid: u32) -> bool {
    let Ok(threads) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return false;
    };
    threads
        .flatten()
        .filter_map(|t| state(&t.path().join("stat")))
        .any(|state| !matches!(state, 'T' | 't' | 'Z' | 'X'))
}

/// Whether a thread of process `pid` holds SIGTERM off now.
#[cfg(target_os = "linux")]
fn holds_sigterm_off(pid: u32) -> bool {
    let Ok(threads) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return false;
    };
    threads.flatten().any(|t| {
        let status = std::fs::read_to_string(t.path().join("status")).unwrap_or_default();
        let held = status.lines().find_map(|l| l.strip_prefix("SigBlk:"));
        let held = held.and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok());
        held.is_some_and(|mask| mask >> (libc::SIGTERM - 1) & 1 == 1)
    })
}

/// The state of a process or a thread, by its `stat`: after the command name,
/// which may hold spaces and ')'.
#[cfg(target_os = "linux")]
fn state(stat: &std::path::Path) -> Option<char> {
    let stat = std::fs::read_to_string(stat).ok()?;
    stat[stat.rfind(')')? + 1..].trim_start().chars().next()
}

/// Whether process `pid` has not ended yet. Its parent may never ask after one
/// that has, as process 1 of many a container.
#[cfg(unix)]
fn runs(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let stat = format!("/proc/{pid}/stat");
        state(stat.as_ref()).is_some_and(|state| !matches!(state, 'Z' | 'X'))
    }
    #[cfg(not(target_os = "linux"))]
    crate::unixproc::is_there(pid)
}

/// Every process under `root`, by parent: from `/proc` on Linux, from
/// `ps` elsewhere.
#[cfg(unix)]
pub(crate) fn descendants(root: u32) -> Vec<u32> {
    let pairs = parents();
    let mut out = Vec::new();
    let mut queue = vec![root];
    while let Some(p) = queue.pop() {
        for &(pid, ppid) in &pairs {
            if ppid == p && pid != root && !out.contains(&pid) {
                out.push(pid);
                queue.push(pid);
            }
        }
    }
    out
}

/// (pid, parent pid) of every process.
#[cfg(target_os = "linux")]
fn parents() -> Vec<(u32, u32)> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // After the command name, which may hold spaces and ')': the
            // state, then the parent.
            let rest = &stat[stat.rfind(')')? + 1..];
            let ppid = rest.split_whitespace().nth(1)?.parse().ok()?;
            Some((pid, ppid))
        })
        .collect()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn parents() -> Vec<(u32, u32)> {
    let Ok(out) = Process::new("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((w.next()?.parse().ok()?, w.next()?.parse().ok()?))
        })
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read as _;

    #[test]
    fn a_variable_for_one_target_is_not_lost_in_the_shell() {
        let vars = [
            ("CC_x86_64-unknown-linux-gnu", "clang -m64"),
            ("CFLAGS_thumbv8m.main-none-eabi", "a\nb"),
            ("CC", "gcc"),
            ("npm_config_//registry.npmjs.org/:_authToken", "secret"),
            ("BASH_FUNC_x-y%%", "() { :; }"),
            ("-n", "x"),
            ("A.B", "x"),
            ("INPUT_NPM-TOKEN", "secret"),
            ("DEPLOY_TOKEN_my-app", "secret"),
            ("DEPLOY_TOKEN_x86-farm", "secret"),
            ("SIGN_KEY_arm-farm", "secret"),
            ("CREDS_x86-farm", "secret"),
            ("TF_VAR_db-login", "secret"),
            ("DATABASE_URL_arm-farm", "postgres://u:secret@h/x"),
            ("spring.datasource.password", "secret"),
            ("my_x-y", "x"),
        ];
        let lost = lost_in_a_shell(vars.iter().map(|(k, v)| (k.into(), v.into())));
        assert_eq!(
            lost,
            [
                "CC_x86_64-unknown-linux-gnu=clang -m64",
                "CFLAGS_thumbv8m.main-none-eabi=a\nb"
            ]
        );
    }

    /// What a command that ended by itself left running, a compiler cache's
    /// server started by the first rustc, goes on for the next build.
    #[test]
    fn what_a_command_leaves_running_outlives_it() {
        let mut child = leashed(OsStr::new("sh"), Priority::Normal)
            .args(["-c", "sleep 60 >/dev/null 2>&1 & echo $!"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let group = child.id();
        let mut pid = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut pid)
            .unwrap();
        let pid: u64 = pid.trim().parse().unwrap();
        let_go(&mut child);
        assert!(child.wait().unwrap().success());
        // Time for a kill that must not come.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let runs = crate::cmd::dev::started(pid).is_some();
        let _ = crate::unixproc::kill_group(group);
        assert!(runs, "it was killed with the command's group");
    }

    /// A build is asked to end while it starts something, as cargo its git:
    /// that ends too, though it was not there yet at a first look, nor when it
    /// was asked and does not end, or holds the signal off. Each `sleep` keeps
    /// the pipe open.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_family_that_grows_is_ended_whole() {
        let grows = "while :; do sleep 30 & done";
        let does_not_end =
            "(trap '' TERM; while :; do sleep 0.02; sleep 30 & done) & sleep 30; wait";
        for n in 0..28 {
            let mut child = Process::new("sh");
            child
                .args(["-c", if n < 20 { grows } else { does_not_end }])
                .stdout(Stdio::piped());
            if n >= 24 {
                crate::unixproc::hold_sigterm_off(&mut child);
            }
            let mut child = child.spawn().unwrap();
            let mut pipe = child.stdout.take().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(10));
            kill_family(&mut child);
            let (gone, all_gone) = std::sync::mpsc::channel();
            std::thread::spawn(move || gone.send(pipe.read_to_end(&mut Vec::new()).is_ok()));
            let all_gone = all_gone.recv_timeout(std::time::Duration::from_secs(10));
            assert_eq!(all_gone, Ok(true), "a process it started goes on");
        }
    }
}
