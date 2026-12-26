//! A cargo that `giong dev` can stop at once with everything it started
//! (rustc, a build script, the linker), and that never outlives `giong dev`:
//! the warm builds (src/cmd/warm.rs), and a build given up for a newer save
//! (src/build.rs).

use std::ffi::OsStr;
use std::io::Write as _;
use std::process::{Child, Command as Process, Stdio};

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
pub(crate) fn leashed(program: &OsStr, priority: Priority) -> Process {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let name = match priority {
            Priority::Normal => "normal",
            Priority::Lowest => "lowest",
        };
        let mut cmd = Process::new("sh");
        cmd.args(["-c", LEASH, name])
            .arg(program)
            .stdin(Stdio::piped())
            .process_group(0);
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read as _;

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
}
