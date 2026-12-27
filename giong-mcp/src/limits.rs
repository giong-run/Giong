//! The limits a container, a pod or a service manager puts on the process:
//! the CPUs it may run on and its CPU quota, its memory, its processes and
//! threads, its open files. They explain what giong chose (how many workers)
//! and what will fail first, so an agent need not guess them from outside.

use std::io;
use std::path::{Path, PathBuf};

use giong_json::{json, Value};

/// How a file of the kernel's is read.
pub(crate) type Read<'a> = &'a dyn Fn(&Path) -> io::Result<String>;

/// What [`limits`] found; `None` where there is no limit or it cannot be read.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Limits {
    /// CPUs in the process's affinity mask (`--cpuset-cpus`, `taskset`).
    pub(crate) cpus: Option<u64>,
    /// The CPU quota, in CPUs (`--cpus`, `resources.limits.cpu`).
    pub(crate) cpu_quota: Option<f64>,
    /// The cgroup's memory limit, in bytes (`--memory`).
    pub(crate) memory: Option<u64>,
    /// The most processes and threads the cgroup may hold (`--pids-limit`).
    pub(crate) pids_max: Option<u64>,
    /// How many it holds now, every process of the container counted.
    pub(crate) pids_current: Option<u64>,
    /// The soft and hard limits on open files (`ulimit -n`, `ulimit -Hn`).
    pub(crate) open_files: Option<u64>,
    pub(crate) open_files_hard: Option<u64>,
}

/// The limits of this process, by `read`. They are in `/proc` and the cgroup
/// file systems, so on systems other than Linux every field is `None`.
pub(crate) fn limits(read: Read) -> Limits {
    let proc = |file: &str| read(&Path::new("/proc/self").join(file)).unwrap_or_default();
    let mut l = limits_in(Path::new("/sys/fs/cgroup"), &proc("cgroup"), read);
    let status = proc("status");
    l.cpus = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .and_then(|list| count_cpus(list.trim()));
    let limits = proc("limits");
    if let Some(line) = limits.lines().find(|l| l.starts_with("Max open files")) {
        let mut fields = line.split_whitespace().skip(3);
        l.open_files = fields.next().and_then(|v| v.parse().ok());
        l.open_files_hard = fields.next().and_then(|v| v.parse().ok());
    }
    l
}

/// The cgroup limits of a process whose `/proc/self/cgroup` reads `own`, with
/// the cgroup file systems mounted at `root`. As in giong-http's memory check,
/// every directory from the process's cgroup up to the mount's root is read
/// (in a container the path names the host's cgroup and may not exist), and
/// the smallest limit wins.
pub(crate) fn limits_in(root: &Path, own: &str, read: Read) -> Limits {
    /// Counted also where there is no limit now: it can get one.
    fn pids(l: &mut Limits, dir: &Path, read: Read) {
        let current = number(&dir.join("pids.current"), read);
        if let Some(max) = number(&dir.join("pids.max"), read) {
            if l.pids_max.map_or(true, |m| max < m) {
                l.pids_max = Some(max);
                l.pids_current = current;
            }
        }
    }
    let mut l = Limits::default();
    for line in own.lines() {
        let mut fields = line.splitn(3, ':');
        let (Some(_), Some(controllers), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let path = path.trim_start_matches('/');
        if controllers.is_empty() {
            // cgroup v2: one hierarchy for every controller.
            for dir in up(root, path) {
                smallest(&mut l.cpu_quota, quota_v2(&dir, read));
                smallest(&mut l.memory, number(&dir.join("memory.max"), read));
                pids(&mut l, &dir, read);
            }
            continue;
        }
        for controller in controllers.split(',') {
            // Mounted under the line's name ("cpu,cpuacct"), with a link per
            // controller on most systems.
            let mut base = root.join(controllers);
            if !base.is_dir() {
                base = root.join(controller);
            }
            match controller {
                "cpu" => {
                    up(&base, path).for_each(|dir| smallest(&mut l.cpu_quota, quota_v1(&dir, read)))
                }
                "memory" => up(&base, path).for_each(|dir| {
                    let limit = dir.join("memory.limit_in_bytes");
                    smallest(&mut l.memory, number(&limit, read))
                }),
                "pids" => up(&base, path).for_each(|dir| pids(&mut l, &dir, read)),
                _ => {}
            }
        }
    }
    l
}

/// `base/path` and each directory above it, up to `base`.
fn up(base: &Path, path: &str) -> impl Iterator<Item = PathBuf> {
    let base = base.to_path_buf();
    let mut next = Some(base.join(path));
    std::iter::from_fn(move || {
        let dir = next.take()?;
        if dir != base && dir.starts_with(&base) {
            next = dir.parent().map(Path::to_path_buf);
        }
        Some(dir)
    })
}

fn smallest<T: PartialOrd>(found: &mut Option<T>, new: Option<T>) {
    if let Some(new) = new {
        if found.as_ref().map_or(true, |f| new < *f) {
            *found = Some(new);
        }
    }
}

/// A number in a file; `max` (v2) or a v1 value near `i64::MAX` means none.
fn number(file: &Path, read: Read) -> Option<u64> {
    let n: u64 = read(file).ok()?.trim().parse().ok()?;
    (n < 1 << 60).then_some(n)
}

/// cgroup v2's `cpu.max`: "quota period" in microseconds, or "max period".
fn quota_v2(dir: &Path, read: Read) -> Option<f64> {
    let text = read(&dir.join("cpu.max")).ok()?;
    let mut fields = text.split_whitespace();
    let quota: f64 = fields.next()?.parse().ok()?;
    let period: f64 = fields.next()?.parse().ok()?;
    (quota > 0.0 && period > 0.0).then(|| quota / period)
}

/// cgroup v1's `cpu.cfs_quota_us` (-1 for none) over `cpu.cfs_period_us`.
fn quota_v1(dir: &Path, read: Read) -> Option<f64> {
    let read = |file: &str| -> Option<f64> { read(&dir.join(file)).ok()?.trim().parse().ok() };
    let quota = read("cpu.cfs_quota_us")?;
    let period = read("cpu.cfs_period_us")?;
    (quota > 0.0 && period > 0.0).then(|| quota / period)
}

/// The CPUs in a list such as `0-3,8,10-11`.
fn count_cpus(list: &str) -> Option<u64> {
    let mut n = 0;
    for part in list.split(',') {
        n += match part.split_once('-') {
            Some((a, b)) => b.parse::<u64>().ok()? - a.parse::<u64>().ok()? + 1,
            None => {
                part.parse::<u64>().ok()?;
                1
            }
        };
    }
    Some(n)
}

pub(crate) fn json(l: &Limits) -> Value {
    json!({
        "cpus": l.cpus,
        "cpu_quota": l.cpu_quota.map(|q| (q * 100.0).round() / 100.0),
        "memory_bytes": l.memory,
        "pids_max": l.pids_max,
        "pids_current": l.pids_current,
        "open_files": l.open_files,
        "open_files_hard": l.open_files_hard,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;

    use super::*;

    /// A cgroup mount of the given files, named for the test. They are empty:
    /// only [`text`] has what they say, as in a sealed process only giong has.
    fn tree(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("giong-mcp-limits-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (path, _) in files {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "").unwrap();
        }
        root
    }

    /// What `file`, in the [`tree`] at `root`, says.
    fn text(root: &Path, files: &[(&str, &str)], file: &Path) -> io::Result<String> {
        let found = files.iter().find(|(path, _)| root.join(path) == file);
        let (_, text) = found.ok_or(io::ErrorKind::NotFound)?;
        Ok(text.to_string())
    }

    #[test]
    fn a_container_on_cgroup_v2() {
        // In a container the process's path names the host's cgroup, which
        // is not mounted: the limits are at the mount's root.
        let files = &[
            ("cpu.max", "150000 100000\n"),
            ("memory.max", "268435456\n"),
            ("pids.max", "100\n"),
            ("pids.current", "7\n"),
        ];
        let root = tree("v2", files);
        let read = |file: &Path| text(&root, files, file);
        let l = limits_in(&root, "0::/system.slice/docker-abc.scope\n", &read);
        assert_eq!(l.cpu_quota, Some(1.5));
        assert_eq!(l.memory, Some(256 << 20));
        assert_eq!((l.pids_max, l.pids_current), (Some(100), Some(7)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_smallest_limit_on_the_path_wins_and_max_is_none() {
        let files = &[
            ("cpu.max", "max 100000\n"),
            ("memory.max", "max\n"),
            ("pids.max", "max\n"),
            ("kubepods/cpu.max", "200000 100000\n"),
            ("kubepods/memory.max", "1073741824\n"),
            ("kubepods/pod1/cpu.max", "max 100000\n"),
            ("kubepods/pod1/memory.max", "536870912\n"),
            ("kubepods/pod1/pids.max", "max\n"),
        ];
        let root = tree("path", files);
        let asked = RefCell::new(Vec::new());
        let read = |file: &Path| {
            asked.borrow_mut().push(file.to_path_buf());
            text(&root, files, file)
        };
        let l = limits_in(&root, "0::/kubepods/pod1\n", &read);
        assert_eq!(l.cpu_quota, Some(2.0));
        assert_eq!(l.memory, Some(512 << 20));
        assert_eq!(l.pids_max, None);
        // Kept for a sealed process, where a limit may be set later.
        assert!(asked
            .borrow()
            .contains(&root.join("kubepods/pod1/pids.current")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cgroup_v1() {
        let files = &[
            ("cpu,cpuacct/docker/x/cpu.cfs_quota_us", "50000\n"),
            ("cpu,cpuacct/docker/x/cpu.cfs_period_us", "100000\n"),
            ("cpu,cpuacct/cpu.cfs_quota_us", "-1\n"),
            ("cpu,cpuacct/cpu.cfs_period_us", "100000\n"),
            ("memory/docker/x/memory.limit_in_bytes", "134217728\n"),
            ("memory/memory.limit_in_bytes", "9223372036854771712\n"),
            ("pids/docker/x/pids.max", "64\n"),
            ("pids/docker/x/pids.current", "3\n"),
        ];
        let root = tree("v1", files);
        let own = "12:pids:/docker/x\n4:cpu,cpuacct:/docker/x\n3:memory:/docker/x\n";
        let read = |file: &Path| text(&root, files, file);
        let l = limits_in(&root, own, &read);
        assert_eq!(l.cpu_quota, Some(0.5));
        assert_eq!(l.memory, Some(128 << 20));
        assert_eq!((l.pids_max, l.pids_current), (Some(64), Some(3)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cpu_lists() {
        assert_eq!(count_cpus("0"), Some(1));
        assert_eq!(count_cpus("0-3"), Some(4));
        assert_eq!(count_cpus("0-3,8,10-11"), Some(7));
        assert_eq!(count_cpus("x"), None);
    }

    /// The limits are read from `/proc`, so only Linux has them; elsewhere
    /// every field is `None`.
    #[test]
    #[cfg(target_os = "linux")]
    fn this_process() {
        let l = limits(&giong::observe::read_file);
        assert!(l.cpus.unwrap() >= 1);
        assert!(l.open_files.unwrap() >= 1);
    }
}
