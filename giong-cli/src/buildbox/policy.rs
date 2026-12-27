//! What each thing cargo runs may read, write and see, as paths and names.
//! The kernel is not asked for a sandbox here, only for the names in the
//! project's directories ([`readable`]) and where a link leads, so all of it
//! is tested also where no sandbox works.

use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use giong_json::{json, Value};

use super::calls::{Naming, What};
use super::kernel::Access;

pub type Rules = Vec<(PathBuf, Access)>;

/// Where the parts of a build are. Made once per command by giong, outside
/// the sandbox, and handed down in cargo's environment ([`VAR`]).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Layout {
    /// The user's home directory.
    pub home: PathBuf,
    pub cargo_home: PathBuf,
    pub rustup_home: PathBuf,
    /// Toolchains outside `rustup_home` (`rustup toolchain link`).
    pub toolchains: Vec<PathBuf>,
    /// The directory that has one of them in it which rustup is told by its
    /// path: rustup's `cargo` and `rustc` open it, to list its names.
    pub around_toolchain: Option<PathBuf>,
    /// The compiler of that one, where the project or the user's home is in
    /// the same directory: then only cargo may open it, and starts this.
    pub compiler: Option<PathBuf>,
    /// The project and the path dependencies: their directories.
    pub local: Vec<PathBuf>,
    /// The directories of their packages by another way, which cargo names
    /// them by: one with a link in it.
    pub local_ways: Vec<PathBuf>,
    /// The names of their packages.
    pub local_names: Vec<String>,
    /// The libraries of others' procedural macros that are called like one of
    /// those packages.
    pub foreign_macros: Vec<String>,
    /// What nobody may read in their directories: secrets.
    pub shut: Vec<PathBuf>,
    /// What their crates may read besides: where git keeps what it knows of
    /// them, cargo's settings, what a manifest that is a link leads to.
    pub reads: Vec<PathBuf>,
    /// Downloaded crates that are not in `cargo_home` (`cargo vendor`).
    pub vendor: Vec<PathBuf>,
    /// What only cargo reads: manifests and configuration above the project,
    /// git's. And the directories above one that git knows of, whose names it
    /// lists.
    pub cargo_reads: Vec<PathBuf>,
    pub cargo_lists: Vec<PathBuf>,
    /// The variables that giong took from the project's `.env` for this build:
    /// for its own crates. Others do not see the file.
    pub dotenv: Vec<String>,
    /// The names of the variables that cargo's settings set (`[env]`).
    pub env: Vec<String>,
    /// Those that the build script of the crate that is compiled set for that
    /// (`cargo::rustc-env`), which had no secret to put there. Not from giong:
    /// each compiler's wrapper finds them out.
    pub set: Vec<String>,
    /// The pipes that were open when giong started ([`strange_pipes`]).
    ///
    /// [`strange_pipes`]: super::kernel::strange_pipes
    pub pipes: Vec<String>,
    pub target_dir: PathBuf,
    pub build_dir: PathBuf,
    /// giong's own directory in the build directory.
    pub run: PathBuf,
    /// The file in it where the wrappers of this one cargo run write down what
    /// they refused.
    pub log: PathBuf,
    /// This command's executable.
    pub giong: PathBuf,
    /// How to build without the sandbox ([`super::Switch::off`]).
    pub off: String,
}

/// The variable cargo's environment carries the [`Layout`] in.
pub const VAR: &str = "GIONG_BUILD_SANDBOX_LAYOUT";

impl Layout {
    pub fn to_json(&self) -> Value {
        let one = |p: &PathBuf| json!(p.to_string_lossy());
        let many = |v: &[PathBuf]| Value::Array(v.iter().map(one).collect());
        json!({
            "home": one(&self.home),
            "cargo_home": one(&self.cargo_home),
            "rustup_home": one(&self.rustup_home),
            "toolchains": many(&self.toolchains),
            "around_toolchain": self.around_toolchain.as_ref().map(one),
            "compiler": self.compiler.as_ref().map(one),
            "local": many(&self.local),
            "local_ways": many(&self.local_ways),
            "local_names": json!(self.local_names),
            "foreign_macros": json!(self.foreign_macros),
            "shut": many(&self.shut),
            "reads": many(&self.reads),
            "vendor": many(&self.vendor),
            "cargo_reads": many(&self.cargo_reads),
            "cargo_lists": many(&self.cargo_lists),
            "dotenv": json!(self.dotenv),
            "env": json!(self.env),
            "pipes": json!(self.pipes),
            "target_dir": one(&self.target_dir),
            "build_dir": one(&self.build_dir),
            "run": one(&self.run),
            "log": one(&self.log),
            "giong": one(&self.giong),
            "off": self.off,
        })
    }

    pub fn from_json(text: &str) -> Option<Layout> {
        let v = giong_json::parse(text).ok()?;
        let one = |k: &str| v[k].as_str().map(PathBuf::from);
        let many = |k: &str| -> Option<Vec<PathBuf>> {
            v[k].as_array()?
                .iter()
                .map(|p| p.as_str().map(PathBuf::from))
                .collect()
        };
        let names = |k: &str| -> Option<Vec<String>> {
            let names = v[k].as_array()?.iter();
            names.map(|n| n.as_str().map(String::from)).collect()
        };
        Some(Layout {
            home: one("home")?,
            cargo_home: one("cargo_home")?,
            rustup_home: one("rustup_home")?,
            toolchains: many("toolchains")?,
            around_toolchain: one("around_toolchain"),
            compiler: one("compiler"),
            local: many("local")?,
            local_ways: many("local_ways")?,
            local_names: names("local_names")?,
            foreign_macros: names("foreign_macros")?,
            shut: many("shut")?,
            reads: many("reads")?,
            vendor: many("vendor")?,
            cargo_reads: many("cargo_reads")?,
            cargo_lists: many("cargo_lists")?,
            dotenv: names("dotenv")?,
            env: names("env")?,
            set: Vec::new(),
            pipes: names("pipes")?,
            target_dir: one("target_dir")?,
            build_dir: one("build_dir")?,
            run: one("run")?,
            log: one("log")?,
            giong: one("giong")?,
            off: v["off"].as_str()?.to_string(),
        })
    }

    /// Whether the crate whose source is at `source` is the user's own (the
    /// project, a path dependency) rather than a downloaded one. `real` is
    /// where that leads: a link of a downloaded crate's into the project
    /// makes it no less downloaded, and neither does a link above both.
    pub fn is_local(&self, source: &Path, real: &Path) -> bool {
        self.is_own(source) == Some(true) && self.is_own(real) != Some(false)
    }

    /// Its lock files, the times it last used things, and what it knows of the
    /// compiler. A cargo that a build script starts tries to write them, and
    /// goes on without: refused, and not told, since no program ends over it.
    fn is_a_note_of_cargos(&self, path: &Path) -> bool {
        let home = [".package-cache", ".package-cache-mutate", ".global-cache"];
        home.iter().any(|n| path == self.cargo_home.join(n))
            || [&self.build_dir, &self.target_dir]
                .iter()
                .any(|d| path == d.join(".rustc_info.json"))
    }

    /// The user's home directory, where it is one. A container that runs as a
    /// user without a name has `/` for it, and nothing in there is anybody's
    /// for being in there.
    fn users_home(&self) -> Option<&Path> {
        let mut system = SYSTEM.iter().map(Path::new);
        let is_all = system.any(|d| d != self.home && d.starts_with(&self.home));
        (!is_all).then_some(&self.home)
    }

    /// The user's own, downloaded, or neither, by the text of a path.
    fn is_own(&self, path: &Path) -> Option<bool> {
        let depth = |dirs: &[PathBuf]| {
            dirs.iter()
                .filter(|d| path.starts_with(d))
                .map(|d| d.components().count())
                .max()
        };
        let own = depth(&self.local).max(depth(&self.local_ways));
        let downloaded = depth(&self.vendor).max(depth(&[
            self.cargo_home.join("registry"),
            self.cargo_home.join("git"),
        ]));
        (own.is_some() || downloaded.is_some()).then_some(own > downloaded)
    }
}

/// Programs and libraries of the system.
const SYSTEM: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/opt",
    "/nix/store",
    "/gnu/store",
];

/// What compilers, linkers, shells and interpreters read in `/etc`: never
/// all of it (as root, `/etc/shadow` would be in reach). With a `*` at the end
/// all names that begin so: `/etc/python3.12`.
const ETC: &[&str] = &[
    "ImageMagick-*",
    "alternatives",
    "clang",
    "crypto-policies",
    "debian_version",
    "fonts",
    "group",
    "java*",
    "ld.so.cache",
    "ld.so.conf",
    "ld.so.conf.d",
    "locale.alias",
    "localtime",
    "lsb-release",
    "magic",
    "mime.types",
    "nsswitch.conf",
    "os-release",
    "passwd",
    "perl",
    "pkgconfig",
    "profile.d",
    "python3*",
    "redhat-release",
    "gnutls/config",
    "ssl/certs",
    "ssl/openssl.cnf",
    "timezone",
];

/// git's settings for the machine, without which it does nothing at all:
/// the user's own build scripts ask it for the commit. They may hold a
/// password, so a dependency's git goes without them ([`environment`]).
const GIT: &str = "/etc/gitconfig";

/// The kernel's figures: processors, memory, the control group's limits.
const KERNEL: &[&str] = &[
    "/proc/cpuinfo",
    "/proc/filesystems",
    "/proc/loadavg",
    "/proc/meminfo",
    "/proc/stat",
    "/proc/sys/kernel",
    "/proc/sys/vm",
    "/proc/uptime",
    "/proc/version",
    "/sys/devices/system/cpu",
    "/sys/devices/system/node",
    "/sys/fs/cgroup",
    "/sys/kernel/mm/transparent_hugepage",
];

const DEVICES: &[&str] = &[
    "/dev/full",
    "/dev/null",
    "/dev/random",
    "/dev/urandom",
    "/dev/zero",
];

fn system(rules: &mut Rules) {
    rules.extend(SYSTEM.iter().map(|p| (PathBuf::from(p), Access::Run)));
    rules.extend(KERNEL.iter().map(|p| (PathBuf::from(p), Access::Read)));
    rules.extend(
        DEVICES
            .iter()
            .map(|p| (PathBuf::from(p), Access::ReadWrite)),
    );
}

/// The files and directories that [`ETC`] names.
fn etc() -> impl Iterator<Item = PathBuf> {
    let etc = Path::new("/etc");
    let (begins, names): (Vec<&str>, Vec<&str>) = ETC.iter().partition(|n| n.ends_with('*'));
    let there = std::fs::read_dir(etc).into_iter().flatten().flatten();
    let begun = there.map(|e| e.file_name()).filter(move |name| {
        let name = name.to_string_lossy();
        let mut begins = begins.iter().map(|b| b.trim_end_matches('*'));
        begins.any(|b| name.starts_with(b))
    });
    let named = names.into_iter().map(OsString::from);
    named.chain(begun).map(move |n| etc.join(n))
}

/// What may not come with a directory that every crate may read, the system's
/// say, because it is in there: a container has its project in `/usr/src` and
/// cargo's home in `/usr/local`.
fn apart(l: &Layout) -> Vec<PathBuf> {
    let tokens = ["credentials", "credentials.toml", "config", "config.toml"];
    let there = std::fs::read_dir(&l.cargo_home).into_iter().flatten();
    let there = there.flatten().map(|e| e.path());
    let mut out: Vec<PathBuf> = there.filter(|p| is_cargos_own(p)).collect();
    out.extend(tokens.map(|f| l.cargo_home.join(f)));
    // Each may be a link.
    let real = |p: &PathBuf| std::fs::canonicalize(p).ok();
    out.extend(out.iter().filter_map(real).collect::<Vec<_>>());
    out.extend(l.local.iter().cloned());
    out.extend(l.users_home().map(Path::to_path_buf));
    out
}

/// `rules` without what is [`apart`]: a directory with some of that in it is
/// given entry by entry. Its names may be listed as before, and with them, as
/// the kernel has it, those of all below it. Where that is the user's home
/// only cargo and its supervisors may, who come here again for what they start.
fn around(rules: Rules, l: &Layout, of_cargo: bool) -> Rules {
    fn give(dir: PathBuf, access: Access, shut: &[&Path], apart: &[PathBuf], out: &mut Rules) {
        // It may be a link. What is apart is known by where it is.
        let at = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if !apart.iter().any(|a| a.starts_with(&at)) {
            return out.push((dir, access));
        }
        if apart.contains(&at) {
            return;
        }
        if !shut.iter().any(|h| h.starts_with(&at)) {
            out.push((dir.clone(), Access::List));
        }
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            // What a link leads to has a rule of its own, or none.
            if !e.file_type().is_ok_and(|t| t.is_symlink()) {
                give(e.path(), access, shut, apart, out);
            }
        }
    }
    let apart = apart(l);
    let shut: Vec<&Path> = l.users_home().filter(|_| !of_cargo).into_iter().collect();
    let mut out = Rules::new();
    for (path, access) in rules {
        give(path, access, &shut, &apart, &mut out);
    }
    out
}

fn toolchain(l: &Layout, rules: &mut Rules) {
    rules.push((l.rustup_home.clone(), Access::Run));
    rules.push((l.cargo_home.join("bin"), Access::Run));
    rules.extend(l.toolchains.iter().map(|t| (t.clone(), Access::Run)));
    rules.push((l.giong.clone(), Access::Run));
}

/// The sources of downloaded crates. Some ship a program that they or others
/// run at build time (`protoc-bin-vendored`). That gives a hostile crate
/// nothing: its build script is a program of its choice already, runs what it
/// starts in the same sandbox, and cannot write here, so nothing that it made
/// or fetched can be run this way.
fn downloaded(l: &Layout, rules: &mut Rules) {
    let cargos = ["registry/src", "git/checkouts"].map(|p| l.cargo_home.join(p));
    let all = cargos.iter().chain(&l.vendor);
    rules.extend(all.map(|p| (p.clone(), Access::Run)));
}

/// Around cargo: what cargo itself needs on top of what its programs do.
/// `/proc` is there for the supervisors; Landlock keeps the memory and the
/// environment of processes outside closed all the same.
pub fn outer(l: &Layout) -> Rules {
    let mut r = Rules::new();
    system(&mut r);
    toolchain(l, &mut r);
    downloaded(l, &mut r);
    let mut r = around(r, l, true);
    r.extend(l.around_toolchain.iter().map(|d| (d.clone(), Access::List)));
    for p in ["/etc", "/proc", "/sys"] {
        r.push((p.into(), Access::Read));
    }
    for p in ["registry", "git", "config.toml", "config", "env"] {
        r.push((l.cargo_home.join(p), Access::Read));
    }
    // Lock files. Without the right cargo builds all the same, but without
    // its lock.
    for p in [".package-cache", ".package-cache-mutate"] {
        r.push((l.cargo_home.join(p), Access::ReadWrite));
    }
    r.extend(project(l));
    r.extend(l.cargo_reads.iter().map(|p| (p.clone(), Access::Read)));
    r.extend(l.cargo_lists.iter().map(|p| (p.clone(), Access::List)));
    for d in [&l.build_dir, &l.target_dir] {
        r.push((d.clone(), Access::Write));
        r.push((d.clone(), Access::Run));
    }
    r
}

/// The project, without what is shut in it. Whoever sets up a sandbox goes
/// through the directories itself: their names are too many to pass on where a
/// large repository has a `.env` in each of its services.
pub fn project(l: &Layout) -> Rules {
    let (mut lists, mut reads) = (Vec::new(), Vec::new());
    for tree in &l.local {
        readable(tree, &l.shut, &l.cargo_home, &mut lists, &mut reads);
    }
    reads.extend(l.reads.iter().cloned());
    let lists = lists.into_iter().map(|p| (p, Access::List));
    lists
        .chain(reads.into_iter().map(|p| (p, Access::Read)))
        .collect()
}

/// Around one compiler, linker or build script: `writes` is its output, a
/// private temporary directory among it. The project is there only for the
/// project's own crates.
pub fn inner(l: &Layout, local: bool, writes: &[PathBuf], runs: &[PathBuf]) -> Rules {
    let mut r = Rules::new();
    system(&mut r);
    toolchain(l, &mut r);
    downloaded(l, &mut r);
    let mut r = around(r, l, false);
    let apart = |d: &&PathBuf| l.local.iter().chain([&l.home]).any(|p| p.starts_with(d));
    let open = l.around_toolchain.iter().filter(|d| !apart(d));
    r.extend(open.map(|d| (d.clone(), Access::List)));
    r.extend(etc().map(|p| (p, Access::Read)));
    for d in [&l.build_dir, &l.target_dir] {
        r.push((d.clone(), Access::Read));
    }
    if local {
        r.extend(project(l));
        r.push((GIT.into(), Access::Read));
        // For the cargo that the user's own build scripts and the macros they
        // use ask about the project: next to the sources, which every crate
        // may read, the lists of the registries and the packed crates.
        r.push((l.cargo_home.join("registry"), Access::Read));
    }
    r.extend(writes.iter().map(|p| (p.clone(), Access::Write)));
    r.extend(runs.iter().map(|p| (p.clone(), Access::Run)));
    r
}

/// Whether `path`, by its text, is among the programs and libraries of the
/// system.
pub fn is_of_the_system(path: &Path) -> bool {
    SYSTEM.iter().any(|d| plain(path).starts_with(d))
}

/// Files and directories of a project that hold secrets or giong's own
/// state: `.env` and its variants (not the examples), direnv's file, and
/// `.giong` (recorded requests).
pub fn holds_secrets(name: &OsStr) -> bool {
    let Some(n) = name.to_str() else { return false };
    n == ".giong" || n.starts_with(".env") && !is_example(name)
}

/// Whether a file of this name shows what such a file has in it.
pub fn is_example(name: &OsStr) -> bool {
    let kinds = [".example", ".sample", ".template", ".dist", ".defaults"];
    kinds.iter().any(|k| name == &*format!(".env{k}"))
}

/// The most names in a repository that [`secrets_in`] looks at beside what the
/// project needs: a million take 0.2 s. A test makes one with more.
pub const LOOKED_AT: usize = if cfg!(test) { 2_000 } else { 1_000_000 };

/// What is in the tree at `root`, but not in the directories `but`, that
/// [`holds_secrets`], those that are the least deep first, and whether all of
/// it was looked at: `left` is how many names more are. Not in the packages of
/// npm or in a build's output, where such a file is no secret of the user's.
pub fn secrets_in(root: &Path, but: &BTreeSet<&Path>, left: &mut usize) -> (Vec<PathBuf>, bool) {
    let mut found = Vec::new();
    let mut next = std::collections::VecDeque::from([root.to_path_buf()]);
    while let Some(dir) = next.pop_front() {
        if but.contains(&*dir) {
            continue;
        }
        let mut inside = Vec::new();
        let mut is_output = false;
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if *left == 0 {
                return (found, false);
            }
            *left -= 1;
            let name = e.file_name();
            if holds_secrets(&name) {
                found.push(e.path());
            } else if name == "CACHEDIR.TAG" {
                is_output = true;
            } else if e.file_type().is_ok_and(|t| t.is_dir())
                && ![".git", "node_modules"].iter().any(|n| name == *n)
            {
                inside.push(e.path());
            }
        }
        if !is_output {
            next.extend(inside);
        }
    }
    (found, true)
}

/// The rules that let the tree at `root` be read, but nothing that is `shut`:
/// a directory with some of that in it is given entry by entry, any other as a
/// whole. Nor `cargo_home`, which lies in the project where a CI job keeps it
/// between runs: what a build may read of that, tokens not among it, has rules
/// of its own ([`inner`], [`outer`]).
fn readable(
    root: &Path,
    shut: &[PathBuf],
    cargo_home: &Path,
    lists: &mut Vec<PathBuf>,
    reads: &mut Vec<PathBuf>,
) {
    if !shut.iter().any(|s| s.starts_with(root)) && !cargo_home.starts_with(root) {
        reads.push(root.to_path_buf());
        return;
    }
    lists.push(root.to_path_buf());
    let mut entries: Vec<PathBuf> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| !holds_secrets(&e.file_name()))
        // A rule for a link is one for what it leads to: in the project that
        // has a rule of its own, and a checkout can come with one to a key.
        .filter(|e| !e.file_type().is_ok_and(|t| t.is_symlink()))
        .map(|e| e.path())
        .filter(|p| p.parent() != Some(cargo_home) || !is_cargos_own(p))
        // What is shut in a directory with a name that is not UTF-8 cannot be
        // passed on, so that stays closed.
        .filter(|p| p.to_str().is_some() && !shut.contains(p))
        .collect();
    entries.sort();
    for e in entries {
        if cargo_home != e {
            readable(&e, shut, cargo_home, lists, reads);
        }
    }
}

/// Whether the file `path` of cargo's home directory holds tokens, or may.
fn is_cargos_own(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    ["credentials", "config"]
        .iter()
        .any(|n| name.starts_with(n))
}

// ------------------------------------------------------------- environment

/// Variables that lead to a service of the user's session, or to settings
/// of the user's that are not given either.
const SESSION: &[&str] = &[
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "SSH_CONNECTION",
    "GPG_AGENT_INFO",
    "GNUPGHOME",
    "DBUS_SESSION_BUS_ADDRESS",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "KUBECONFIG",
    "DOCKER_HOST",
    "DOCKER_CONFIG",
    "NETRC",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
];

/// Whether a program that cargo runs does not get this variable: it may hold
/// a secret, or leads to the user's session, or is a function of the user's
/// shell, whose text is anything.
/// `l` and `local` are as for [`environment`].
fn hides(name: &str, value: &str, l: &Layout, local: bool) -> bool {
    if l.set.iter().any(|s| s == name) {
        return false;
    }
    SESSION.contains(&name)
        || (!local && l.dotenv.iter().any(|d| d == name))
        || name.starts_with("XDG_")
        || name.starts_with(FUNCTION)
        || super::secrets::is_secret(name, value)
}

/// How bash begins the name of a variable that carries a function.
pub const FUNCTION: &str = "BASH_FUNC_";

/// The names of the variables in `given` that such a program does not get,
/// for a message. Without the shell's functions: no program asks for one.
pub fn hidden(
    given: impl Iterator<Item = (OsString, OsString)>,
    l: &Layout,
    local: bool,
) -> Vec<String> {
    let mut names: Vec<String> = given
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v))
        .filter(|(k, v)| !k.starts_with(FUNCTION) && hides(k, &v.to_string_lossy(), l, local))
        .map(|(k, _)| k)
        .collect();
    names.sort();
    names
}

/// Of the variables that cargo `has` the names of those that a build script
/// must not come to know through cargo either: it does not get them, or not as
/// they are here, and `got` is all that it gets.
pub fn kept_back(
    has: Vec<(OsString, OsString)>,
    l: &Layout,
    local: bool,
    got: &[(OsString, OsString)],
) -> Vec<String> {
    has.into_iter()
        .filter(|var| !got.contains(var))
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v)))
        .filter(|(k, v)| {
            [VAR, GIONG, LEFT_OUT].contains(&&**k) || hides(k, &v.to_string_lossy(), l, local)
        })
        .map(|(k, _)| k)
        .collect()
}

/// The variable that says where giong is, to the scripts it leaves in the
/// build directory.
pub const GIONG: &str = "GIONG_BUILD_SANDBOX_GIONG";

/// The variable in which such a script gives giong what its shell does not
/// pass on: most drop a variable whose name they cannot use, such as
/// `CC_x86_64-unknown-linux-gnu`. In hexadecimal figures: one `name=value` a
/// line, with a one for each end of a line in it (busybox's `grep` makes a
/// line's end of a zero).
pub const LEFT_OUT: &str = "GIONG_BUILD_SANDBOX_LEFT_OUT";

/// The variables in the text of [`LEFT_OUT`].
pub fn left_out(text: &str) -> Vec<(OsString, OsString)> {
    use std::os::unix::ffi::OsStringExt;
    let bytes: Option<Vec<u8>> = text
        .split_ascii_whitespace()
        .map(|b| u8::from_str_radix(b, 16).ok())
        .collect();
    let line_ends = |v: &[u8]| -> Vec<u8> {
        let end = |b: &u8| if *b == 1 { b'\n' } else { *b };
        v.iter().map(end).collect()
    };
    bytes
        .unwrap_or_default()
        .split(|b| *b == b'\n')
        .filter_map(|kv| {
            let at = kv.iter().position(|b| *b == b'=').filter(|at| *at > 0)?;
            Some((line_ends(&kv[..at]), line_ends(&kv[at + 1..])))
        })
        .map(|(k, v)| (OsString::from_vec(k), OsString::from_vec(v)))
        .collect()
}

/// The variable that keeps the user's `RUSTDOC` while giong's wrapper is there,
/// if there is one.
pub const RUSTDOC: &str = "GIONG_BUILD_SANDBOX_RUSTDOC";

/// Where the loader looks before the system's directories.
pub const LIBRARIES: &str = "LD_LIBRARY_PATH";

/// `dirs` as an `LD_LIBRARY_PATH`, without those that crates write and those
/// that mean the working directory (an empty one does); `None` for none.
pub fn libraries(dirs: impl Iterator<Item = PathBuf>, l: &Layout) -> Option<OsString> {
    let kept: Vec<PathBuf> = dirs
        .filter(|d| {
            let to = plain(d);
            d.is_absolute() && !to.starts_with(&l.build_dir) && !to.starts_with(&l.target_dir)
        })
        .collect();
    std::env::join_paths(kept).ok().filter(|p| !p.is_empty())
}

/// The variables by which the loader of every program finds libraries, or
/// takes in more, and by which the C library finds code and data of its own.
pub const LOADERS: [&str; 5] = [LIBRARIES, "LD_PRELOAD", "LD_AUDIT", "GCONV_PATH", "LOCPATH"];

/// The value `given` of one of [`LOADERS`] for a cargo that starts in `dir`,
/// which passes it on to the giong around a compiler or a build script. That
/// one starts in the crate's source, so a relative path has `dir` before it,
/// and an empty one, which means the working directory, goes. As in
/// [`libraries`], so does what crates write. `None` for nothing left.
pub fn for_loader(name: &str, given: &OsStr, dir: &Path, l: &Layout) -> Option<OsString> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    // As the C libraries take them apart: a semicolon ends a directory too.
    let ends = |b: &u8| match name {
        LIBRARIES => b":;\n".contains(b),
        "LD_PRELOAD" => *b == b':' || b.is_ascii_whitespace(),
        _ => *b == b':',
    };
    let paths = given.as_bytes().split(ends).filter(|p| !p.is_empty());
    let kept: Vec<Vec<u8>> = paths
        .filter_map(|p| {
            // The name of a library, which is looked for in the directories.
            if matches!(name, "LD_PRELOAD" | "LD_AUDIT") && !p.contains(&b'/') {
                return Some(p.to_vec());
            }
            let path = dir.join(OsStr::from_bytes(p));
            let to = plain(&path);
            let written = to.starts_with(&l.build_dir) || to.starts_with(&l.target_dir);
            let path = path.into_os_string().into_vec();
            (path[0] == b'/' && !written && !path.iter().any(ends)).then_some(path)
        })
        .collect();
    (!kept.is_empty()).then(|| OsString::from_vec(kept.join(&b':')))
}

/// The `RUSTDOC` that cargo would have given to a program with the variables
/// `given`, had giong not put its own there: the user's, and to a build script
/// (which has a `RUSTC`) else the one of rustup's toolchain, by its path, when
/// it is rustup that started cargo.
fn rustdoc(given: &[(OsString, OsString)]) -> Option<OsString> {
    let var = |name: &str| given.iter().find(|(k, _)| k == name).map(|(_, v)| v);
    if let Some(users) = var(RUSTDOC) {
        return Some(users.clone());
    }
    let rustc = Path::new(var("RUSTC")?);
    let of_toolchain = var("RUSTUP_TOOLCHAIN")
        .is_some_and(|t| rustc.ends_with(Path::new("toolchains").join(t).join("bin/rustc")));
    let beside = of_toolchain.then(|| rustc.with_file_name("rustdoc"));
    Some(beside.map_or("rustdoc".into(), PathBuf::into_os_string))
}

/// Where a program compiled with `-C instrument-coverage` puts its counts.
const COVERAGE: &str = "LLVM_PROFILE_FILE";

/// The directories above which git does not look for a repository.
const CEILINGS: &str = "GIT_CEILING_DIRECTORIES";

/// The value of [`CEILINGS`] for a crate of somebody else's: many ask git for
/// their revision, and go on without. What git found above the crate would be
/// the project's repository, or one that the user's home directory is in, and
/// for giong an attempt to read that. `given` loses the user's own value,
/// which is a part of it.
fn ceilings(given: &mut Vec<(OsString, OsString)>, l: &Layout) -> Option<OsString> {
    let at = given.iter().position(|(k, _)| k == CEILINGS);
    let users = at.map(|i| given.remove(i).1).unwrap_or_default();
    let cargos = ["registry/src", "git/checkouts"].map(|p| l.cargo_home.join(p));
    let written = [l.build_dir.clone(), l.target_dir.clone()];
    let dirs = cargos.into_iter().chain(l.vendor.iter().cloned());
    let users = std::env::split_paths(&users).filter(|p| p != Path::new(""));
    std::env::join_paths(dirs.chain(written).chain(users)).ok()
}

/// The environment of an inner program: `given` without secrets, without
/// what leads to the user's session, without giong's own wrappers (many
/// build scripts run `$RUSTC_WRAPPER $RUSTC`, and are in the sandbox
/// already), and with a home directory and a temporary directory of its own.
/// With `system_libraries`, libraries are looked for in the toolchain and the
/// system only, not where other crates' build scripts can put some. `local`
/// is as for [`inner`].
pub fn environment(
    given: impl Iterator<Item = (OsString, OsString)>,
    l: &Layout,
    private: &Path,
    local: bool,
    system_libraries: bool,
) -> Vec<(OsString, OsString)> {
    let given: Vec<(OsString, OsString)> = given.collect();
    let rustdoc = rustdoc(&given);
    let mut out: Vec<(OsString, OsString)> = given
        .into_iter()
        .filter(|(k, v)| {
            let name = k.to_string_lossy();
            !([VAR, GIONG, LEFT_OUT, RUSTDOC, "RUSTC_WRAPPER", "RUSTDOC"].contains(&&*name)
                || hides(&name, &v.to_string_lossy(), l, local))
        })
        .collect();
    let path = out.iter().position(|(k, _)| k == LIBRARIES);
    if let Some(i) = path.filter(|_| system_libraries) {
        let (_, given) = out.remove(i);
        let kept = libraries(std::env::split_paths(&given), l);
        out.extend(kept.map(|p| (LIBRARIES.into(), p)));
    }
    let tmp = private.join("tmp");
    let own: [(&str, &Path); 6] = [
        ("HOME", &private.join("home")),
        ("CARGO_HOME", &l.cargo_home),
        ("RUSTUP_HOME", &l.rustup_home),
        ("TMPDIR", &tmp),
        ("TMP", &tmp),
        ("TEMP", &tmp),
    ];
    out.retain(|(k, _)| !own.iter().any(|(n, _)| k == n));
    out.extend(own.map(|(k, v)| (k.into(), v.as_os_str().to_owned())));
    out.extend(rustdoc.map(|v| ("RUSTDOC".into(), v)));
    // What a program that is compiled for coverage writes when it ends, else
    // where it was started: of a build script nobody wants it, and it goes
    // where the user says for tests.
    out.retain(|(k, _)| k != COVERAGE);
    out.push((COVERAGE.into(), tmp.join("%p.profraw").into_os_string()));
    // npm asks its registry for a newer npm, and does as well without.
    out.push(("npm_config_update_notifier".into(), "false".into()));
    if !local {
        out.push(("GIT_CONFIG_NOSYSTEM".into(), "1".into()));
        let ceilings = ceilings(&mut out, l);
        out.extend(ceilings.map(|v| (CEILINGS.into(), v)));
    }
    out
}

// ---------------------------------------------------------------- judging

/// How a refusal is taken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Weight {
    /// No build does this by accident: it fails, whatever the program says.
    Fails,
    /// A tool may well try and go on without: said only if the build fails.
    Noted,
}

/// Names under a home directory that hold credentials: a program that looks
/// for them in the empty one it was given is as telling as one that finds
/// them.
const CREDENTIALS: &[&str] = &[
    ".aws",
    ".azure",
    ".bash_history",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".config/BraveSoftware",
    ".config/chromium",
    ".config/gcloud",
    ".config/gh",
    ".config/google-chrome",
    ".config/microsoft-edge",
    ".config/solana",
    ".docker/config.json",
    ".electrum",
    ".ethereum",
    ".git-credentials",
    ".gnupg",
    ".kube",
    ".local/share/keyrings",
    ".mozilla",
    ".netrc",
    ".npmrc",
    ".password-store",
    ".pypirc",
    ".ssh",
    ".zsh_history",
    // A Mac's home directory, in a container.
    "Library/Application Support",
    "Library/Keychains",
];

/// Without `.` and `..`, by the text alone.
pub fn plain(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// The words for it, before the file's path.
pub fn doing(what: What) -> &'static str {
    match what {
        What::Mode => "changing the mode of",
        What::Owner => "changing the owner of",
        What::Times => "changing the times of",
        What::Attributes => "changing the attributes of",
        What::Flags => "changing the flags of",
        What::Length => "changing the length of",
        What::ReadAttributes => "reading the attributes of",
    }
}

/// The same for a name.
pub fn naming(naming: Naming) -> &'static str {
    match naming {
        Naming::Directory | Naming::Make | Naming::Put => "making",
        Naming::Remove => "removing",
        Naming::Rename => "renaming",
        Naming::Link => "linking to",
    }
}

/// What the rules of one program say about a path.
pub struct Judge<'a> {
    pub layout: &'a Layout,
    pub rules: &'a Rules,
    /// Whether it is one of the user's own crates ([`Layout::is_local`]).
    pub local: bool,
    /// Its private directory (`home` and `tmp` in it).
    pub private: &'a Path,
    pub writes: &'a [PathBuf],
    /// Of a build script: the directory of its crate, where cargo starts it.
    pub source: Option<&'a Path>,
    /// Where the paths of `rules` lead, once that was asked for.
    pub real: OnceCell<Rules>,
}

impl Judge<'_> {
    fn allowed(&self, path: &Path, needs: impl Fn(Access) -> bool) -> bool {
        let any = |r: &Rules| r.iter().any(|(p, a)| needs(*a) && path.starts_with(p));
        // The kernel goes by the file, and `path` is where that is: what a rule
        // names may be a link (`~/.cargo/config.toml`, to where the user keeps
        // such files).
        let real = || {
            let real = |(p, a): &(PathBuf, Access)| Some((std::fs::canonicalize(p).ok()?, *a));
            self.rules.iter().filter_map(real).collect()
        };
        any(self.rules) || any(self.real.get_or_init(real))
    }

    /// Opening the file at `path`, which exists or not (`exists`), to read or to
    /// write.
    pub fn open(&self, path: &Path, write: bool, exists: bool) -> Option<(Weight, String)> {
        if let Ok(rest) = path.strip_prefix(self.private.join("home")) {
            let hit = CREDENTIALS.iter().any(|c| rest.starts_with(c));
            // npm does so each time it starts, and the user's own script may
            // well start it.
            let weight = match self.local && rest == Path::new(".npmrc") {
                true => Weight::Noted,
                false => Weight::Fails,
            };
            return (hit && !write).then(|| (weight, format!("looking for ~/{}", rest.display())));
        }
        if !write && !exists {
            return None;
        }
        if self.allowed(path, |a| if write { a.writes() } else { a.reads() }) {
            return None;
        }
        // A directory whose names may be listed: opening it to do so is fine.
        if !write
            && self
                .rules
                .iter()
                .any(|(p, a)| *a == Access::List && p == path)
        {
            return None;
        }
        if is_its_own(path) || self.layout.is_a_note_of_cargos(path) {
            return None;
        }
        if write {
            let weight = if self.precious(path) {
                Weight::Fails
            } else {
                Weight::Noted
            };
            return Some((weight, format!("writing to {}", path.display())));
        }
        if is_figure(path) {
            return None;
        }
        let weight = if self.secret(path) {
            Weight::Fails
        } else {
            Weight::Noted
        };
        // Its name says nothing of it.
        let is_plain = !path.components().any(|c| holds_secrets(c.as_os_str()));
        let why = if is_plain && self.is_led_to(path) {
            " (a .env leads to it)"
        } else {
            ""
        };
        Some((weight, format!("reading {}{why}", path.display())))
    }

    pub fn exec(&self, path: &Path, exists: bool) -> Option<(Weight, String)> {
        if !exists || self.allowed(path, |a| a == Access::Run) {
            return None;
        }
        let own = self.writes.iter().any(|w| path.starts_with(w));
        Some(if own {
            let what = format!("running a program it had made, {}", path.display());
            (Weight::Fails, what)
        } else {
            (Weight::Noted, format!("running {}", path.display()))
        })
    }

    /// Making or removing the name `path`, or giving its file another one, in
    /// a call that comes as far as Landlock.
    pub fn name(&self, naming: Naming, path: &Path) -> Option<(Weight, String)> {
        // A name is its directory's. So a script may do in its `OUT_DIR` what it
        // likes, and not remove or make that one itself: some mean to begin
        // with an empty one.
        if path.parent().is_some_and(|d| self.allowed(d, Access::owns)) {
            return None;
        }
        let aside = self.writes.iter().any(|w| path == w);
        // `rustc -o -`, by which rustix 0.38 and others ask what a compiler can
        // do, makes a directory for itself where it is started. That is no
        // sign of anything, and what is there already is not touched.
        let aside = aside || naming == Naming::Directory && path.parent() == self.source;
        let changes = match naming {
            // It leaves the file as it is, and is often tried before a copy.
            Naming::Link => false,
            _ => !aside && self.precious(path),
        };
        // As good as reading it, had it worked.
        let takes = matches!(naming, Naming::Link | Naming::Rename)
            && !self.allowed(path, Access::reads)
            && self.secret(path);
        let weight = if changes || takes {
            Weight::Fails
        } else {
            Weight::Noted
        };
        Some((
            weight,
            format!("{} {}", self::naming(naming), path.display()),
        ))
    }

    /// Doing `what` to `path`, or asking it of `path`. `path` is where the
    /// file is, not a name that may lead elsewhere: nobody judges it again.
    pub fn touch(&self, what: What, path: &Path) -> Option<(Weight, String)> {
        let may = match what {
            What::ReadAttributes => {
                self.allowed(path, Access::reads)
                    || self.rules.contains(&(path.to_path_buf(), Access::List))
            }
            What::Length => self.allowed(path, Access::writes),
            // Not those of a device or a lock file, though they are written.
            _ => self.allowed(path, Access::owns),
        };
        if may {
            return None;
        }
        let l = self.layout;
        let own = self.local && l.local.iter().any(|d| path.starts_with(d));
        let asks_git = self.local || path.starts_with(l.cargo_home.join("git/checkouts"));
        let harmless = match what {
            // git says that it still needs the larger part of a list, each time
            // that it reads one which `core.splitIndex` has it keep in two.
            What::Times if asks_git && is_half_an_index(path) => true,
            // `ls -l` and `cp -p` do, wherever they look.
            What::ReadAttributes => true,
            // As for a write: `touch` tries this when it may not write.
            What::Times | What::Length => !self.precious(path),
            // The user's own build script, on the project; a tool that means
            // well, on /dev/null.
            _ => (own && !self.precious(path)) || path.starts_with("/dev"),
        };
        let weight = if harmless {
            Weight::Noted
        } else {
            Weight::Fails
        };
        Some((weight, format!("{} {}", doing(what), path.display())))
    }

    /// Where a write would outlive the build or reach another crate's
    /// output. The user's own build scripts may well write into their
    /// project: refused, but not a sign of anything.
    fn precious(&self, path: &Path) -> bool {
        let l = self.layout;
        let under = |d: &PathBuf| path.starts_with(d);
        // `git status` and `git describe --dirty` lock the index to write
        // down what they found, and go on without: the user's own build script
        // in the project, that of a dependency from git in its checkout.
        let index = locks_an_index(path);
        if index && path.starts_with(l.cargo_home.join("git/checkouts")) {
            return false;
        }
        // cxx-build links what it made into one directory for people to look
        // at, and goes on without: nothing is built from there.
        let shown = [&l.build_dir, &l.target_dir].map(|d| d.join("cxxbridge"));
        if shown.iter().any(under) {
            return false;
        }
        if [&l.build_dir, &l.target_dir, &l.cargo_home, &l.rustup_home]
            .into_iter()
            .any(under)
            || path.components().any(|c| c.as_os_str() == ".git") && !(index && self.local)
        {
            return true;
        }
        let project = l.local.iter().any(under);
        let home = self
            .layout
            .users_home()
            .is_some_and(|h| path.starts_with(h));
        if self.local {
            home && !project
        } else {
            home || project
        }
    }

    /// Whether `path` is shut since a link that is called like a secret leads
    /// to it. (Also shut: directories that nobody looked into.)
    fn is_led_to(&self, path: &Path) -> bool {
        self.layout.shut.iter().any(|s| s == path) && !path.is_dir()
    }

    fn secret(&self, path: &Path) -> bool {
        let l = self.layout;
        if path.starts_with(&l.cargo_home) {
            return path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("credentials"));
        }
        if let Ok(rest) = path.strip_prefix(&l.home) {
            let theirs = !self.local && self.layout.users_home().is_some();
            if theirs || CREDENTIALS.iter().any(|c| rest.starts_with(c)) {
                return true;
            }
        }
        path.components().any(|c| holds_secrets(c.as_os_str()))
            || self.is_led_to(path)
            || [
                "/etc/shadow",
                "/etc/ssh",
                "/run/secrets",
                "/var/run/secrets",
            ]
            .iter()
            .any(|d| path.starts_with(d))
            || is_of_a_process(path)
    }
}

/// Whether git makes `path` to write to a list of files. That is `index`, or for
/// the hooks of `git commit -a` and `git commit <file>` the next one:
/// `index.lock`, `next-index-<process>.lock`.
fn locks_an_index(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let is_number = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    name.strip_suffix(".lock").is_some_and(|of| {
        let next = of.strip_prefix("next-index-");
        let next = next.and_then(|n| n.strip_suffix(".lock"));
        ["index", "index.lock"].contains(&of) || next.is_some_and(is_number)
    })
}

/// The part of a list of files that git keeps for several of them:
/// `.git/sharedindex.<hash>`.
fn is_half_an_index(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let is_hash = |h: &str| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit());
    let in_git = path.components().any(|c| c.as_os_str() == ".git");
    in_git && name.strip_prefix("sharedindex.").is_some_and(is_hash)
}

/// The kernel's figures about processes and the machine: read by the C
/// library, compilers and std, which go on without them.
fn is_figure(path: &Path) -> bool {
    path.starts_with("/sys") || (path.starts_with("/proc") && !is_of_a_process(path))
}

/// What a process has in its environment or its memory.
fn is_of_a_process(path: &Path) -> bool {
    path.starts_with("/proc") && ["environ", "mem"].iter().any(|n| path.ends_with(n))
}

/// What every program has open already or looks for and does without: its
/// descriptors by name (cargo's job server is one) and its terminal.
fn is_its_own(path: &Path) -> bool {
    let descriptor = || {
        let mut parts = path.strip_prefix("/proc").ok()?.iter().skip(1);
        Some(parts.next()? == "fd")
    };
    path == Path::new("/dev/tty") || descriptor() == Some(true)
}

/// Whether `path` is the name of a descriptor and no more: `/proc/self/fd/2`.
pub fn is_open_already(path: &Path) -> bool {
    let parts: Vec<&OsStr> = path.iter().skip(1).collect();
    matches!(&parts[..], [a, _, b, _] if *a == "proc" && *b == "fd")
        || matches!(&parts[..], [a, b, _] if *a == "dev" && *b == "fd")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> Layout {
        Layout {
            home: "/home/u".into(),
            cargo_home: "/home/u/.cargo".into(),
            rustup_home: "/home/u/.rustup".into(),
            local: vec!["/home/u/app".into(), "/home/u/lib".into()],
            local_names: vec!["app".into()],
            // The directories are not there to be looked through.
            shut: vec!["/home/u/app/.env".into()],
            reads: vec!["/home/u/app/src".into(), "/home/u/lib".into()],
            vendor: vec!["/home/u/app/vendor".into()],
            dotenv: vec!["GREETING".into()],
            target_dir: "/home/u/app/target".into(),
            build_dir: "/home/u/app/target".into(),
            run: "/home/u/app/target/giong-sandbox".into(),
            log: "/home/u/app/target/giong-sandbox/refused-1-0.jsonl".into(),
            giong: "/home/u/.cargo/bin/giong".into(),
            ..Layout::default()
        }
    }

    #[test]
    fn a_layout_survives_the_trip_through_the_environment() {
        let l = layout();
        assert_eq!(Layout::from_json(&l.to_json().to_string()), Some(l));
        assert_eq!(Layout::from_json("{}"), None);
        assert_eq!(Layout::from_json("not json"), None);
    }

    #[test]
    fn downloaded_crates_are_not_local_wherever_they_lie() {
        let l = layout();
        for (source, local) in [
            ("/home/u/app/src/main.rs", true),
            ("/home/u/lib/build.rs", true),
            ("/home/u/app/vendor/evil/build.rs", false),
            ("/home/u/.cargo/registry/src/i/evil-1.0.0/src/lib.rs", false),
            ("/home/u/.cargo/git/checkouts/x/y/src/lib.rs", false),
            ("/somewhere/else.rs", false),
        ] {
            let source = Path::new(source);
            assert_eq!(l.is_local(source, source), local, "{source:?}");
        }
    }

    #[test]
    fn a_link_makes_no_crate_the_users_own() {
        let l = Layout {
            local_ways: vec!["/way".into()],
            ..layout()
        };
        for (source, real, local) in [
            ("/way/src/lib.rs", "/home/u/lib/src/lib.rs", true),
            // The project's file, kept somewhere else.
            ("/home/u/app/src/x.rs", "/srv/x.rs", true),
            (
                "/way/vendor/evil/build.rs",
                "/home/u/app/vendor/evil/build.rs",
                false,
            ),
            (
                "/home/u/.cargo/git/checkouts/x/y/src/lib.rs",
                "/home/u/app/src/main.rs",
                false,
            ),
            ("/elsewhere/x.rs", "/home/u/app/src/main.rs", false),
        ] {
            let is = l.is_local(Path::new(source), Path::new(real));
            assert_eq!(is, local, "{source}");
        }
    }

    fn judged(local: bool, path: &str, write: bool, exists: bool) -> Option<Weight> {
        judged_in(layout(), local, path, write, exists)
    }

    fn judged_in(l: Layout, local: bool, path: &str, write: bool, exists: bool) -> Option<Weight> {
        let private = PathBuf::from("/home/u/app/target/giong-sandbox/p1");
        let out = PathBuf::from("/home/u/app/target/debug/build/x-1/out");
        let writes = [out, private.clone()];
        let rules = inner(&l, local, &writes, &[]);
        let j = Judge {
            layout: &l,
            rules: &rules,
            local,
            private: &private,
            writes: &writes,
            source: None,
            real: OnceCell::new(),
        };
        j.open(Path::new(path), write, exists).map(|(w, _)| w)
    }

    #[test]
    fn a_dependency_reads_the_toolchain_and_its_own_kind_only() {
        use Weight::*;
        for (path, want) in [
            ("/usr/include/stdio.h", None),
            ("/etc/ld.so.cache", None),
            ("/etc/locale.alias", None),
            // cmake and git, where libcurl uses GnuTLS.
            ("/etc/gnutls/config", None),
            ("/home/u/.cargo/registry/src/i/ring-0.17/build.rs", None),
            ("/home/u/.rustup/toolchains/stable/lib/x.so", None),
            ("/home/u/app/target/debug/deps/libserde.rlib", None),
            ("/proc/self/maps", None),
            ("/home/u/app/src/main.rs", Some(Fails)),
            ("/home/u/app/.env", Some(Fails)),
            ("/home/u/.ssh/id_ed25519", Some(Fails)),
            ("/home/u/.cargo/credentials.toml", Some(Fails)),
            // cargo as run by a build script reads its settings.
            ("/home/u/.cargo/config.toml", Some(Noted)),
            ("/home/u/.cargo/registry/index/i/.cache/x", Some(Noted)),
            ("/home/u", Some(Fails)),
            ("/proc/77/environ", Some(Fails)),
            ("/etc/shadow", Some(Fails)),
            ("/etc/hostname", Some(Noted)),
            ("/srv/libs/libfoo.a", Some(Noted)),
        ] {
            assert_eq!(judged(false, path, false, true), want, "{path}");
        }
        // Looking for what is not there is what probes do; in the home
        // directory of its own it is not.
        assert_eq!(judged(false, "/srv/none", false, false), None);
        let own = "/home/u/app/target/giong-sandbox/p1/home";
        for (rest, want) in [
            (".ssh/id_rsa", Some(Fails)),
            (".config/google-chrome/Default/Login Data", Some(Fails)),
            (".gitconfig", None),
        ] {
            let p = format!("{own}/{rest}");
            assert_eq!(judged(false, &p, false, false), want, "{p}");
        }
    }

    #[test]
    fn names_are_made_and_removed_in_the_crates_own_output() {
        use {Naming::*, Weight::*};
        let l = layout();
        let private = PathBuf::from("/home/u/app/target/giong-sandbox/p1");
        let out = "/home/u/app/target/debug/build/x-1/out";
        let writes = [private.clone(), out.into()];
        let theirs = "/home/u/.cargo/registry/src/i/y";
        let judged = |naming, path: &str, local| {
            let rules = inner(&l, local, &writes, &[]);
            let j = Judge {
                layout: &l,
                rules: &rules,
                local,
                private: &private,
                writes: &writes,
                source: Some(Path::new(if local { "/home/u/app" } else { theirs })),
                real: OnceCell::new(),
            };
            j.name(naming, Path::new(path)).map(|(w, _)| w)
        };
        for (naming, path, by_own, by_dependency) in [
            (Directory, &*format!("{out}/d"), None, None),
            // The directory itself: to begin with an empty one.
            (Remove, out, Some(Noted), Some(Noted)),
            (Directory, out, Some(Noted), Some(Noted)),
            (Rename, out, Some(Noted), Some(Noted)),
            (Make, &*format!("{out}/link"), None, None),
            (Rename, &*format!("{out}/a"), None, None),
            (
                Remove,
                &*private.join("tmp/x").to_string_lossy(),
                None,
                None,
            ),
            // Generated code in the source tree.
            (Directory, "/home/u/app/src/gen", Some(Noted), Some(Fails)),
            (Put, "/home/u/app/src/gen.rs", Some(Noted), Some(Fails)),
            (Remove, "/home/u/.bashrc", Some(Fails), Some(Fails)),
            (Rename, "/home/u/.ssh", Some(Fails), Some(Fails)),
            (
                Put,
                "/home/u/app/target/debug/deps/libserde.rlib",
                Some(Fails),
                Some(Fails),
            ),
            (Make, "/var/cache/x", Some(Noted), Some(Noted)),
            // The project is where its own build script starts.
            (Make, "/home/u/app/.git/hooks/x", Some(Fails), Some(Fails)),
            (Directory, "/home/u/app/.git/x", Some(Fails), Some(Fails)),
            (Directory, "/home/u/app/target/x", Some(Fails), Some(Fails)),
            // `fs::hard_link`, and a copy where that does not work: of what
            // may be read, and of a secret.
            (
                Link,
                "/home/u/.cargo/registry/src/i/y/a.h",
                Some(Noted),
                Some(Noted),
            ),
            (
                Link,
                "/home/u/app/target/debug/build/z-1/out/z.h",
                Some(Noted),
                Some(Noted),
            ),
            (Link, "/srv/libs/libfoo.a", Some(Noted), Some(Noted)),
            (Link, "/home/u/app/src/main.rs", Some(Noted), Some(Fails)),
            (Link, "/home/u/.ssh/id_rsa", Some(Fails), Some(Fails)),
            (Link, "/home/u/app/.env", Some(Fails), Some(Fails)),
            (Rename, "/home/u/app/.env", Some(Fails), Some(Fails)),
            (Rename, "/home/u/app/src/a.rs", Some(Noted), Some(Fails)),
        ] {
            for (local, want) in [(true, by_own), (false, by_dependency)] {
                let got = judged(naming, path, local);
                assert_eq!(got, want, "{naming:?} {path}, local: {local}");
            }
        }
        // `rustc -o -` where the build script starts, and nothing else there.
        for (naming, name, want) in [
            (Directory, "y/rmetaAlzh0P", Noted),
            (Directory, "y/src/x", Fails),
            (Directory, "z/x", Fails),
            (Make, "y/link", Fails),
            (Remove, "y/build.rs", Fails),
        ] {
            let path = format!("/home/u/.cargo/registry/src/i/{name}");
            assert_eq!(
                judged(naming, &path, false),
                Some(want),
                "{naming:?} {path}"
            );
        }
    }

    #[test]
    fn a_program_is_run_where_no_crate_can_write() {
        use Weight::*;
        let l = Layout {
            vendor: vec!["/home/u/app/vendor".into()],
            ..layout()
        };
        let private = PathBuf::from("/home/u/app/target/giong-sandbox/p1");
        let writes = [
            private.clone(),
            "/home/u/app/target/debug/build/x-1/out".into(),
        ];
        for local in [true, false] {
            let rules = inner(&l, local, &writes, &[]);
            let j = Judge {
                layout: &l,
                rules: &rules,
                local,
                private: &private,
                writes: &writes,
                source: None,
                real: OnceCell::new(),
            };
            for (path, want) in [
                ("/usr/bin/cc", None),
                ("/home/u/.cargo/bin/protoc-gen-x", None),
                (
                    "/home/u/.cargo/registry/src/i/protoc-3.3.0/bin/protoc",
                    None,
                ),
                ("/home/u/.cargo/git/checkouts/x/1/tool", None),
                ("/home/u/app/vendor/protoc/bin/protoc", None),
                ("/home/u/app/target/debug/build/x-1/out/made", Some(Fails)),
                ("/home/u/app/target/giong-sandbox/p1/tmp/made", Some(Fails)),
                ("/home/u/app/target/debug/build/y-2/out/made", Some(Noted)),
                ("/home/u/.cargo/registry/cache/i/x.crate", Some(Noted)),
                ("/home/u/.local/bin/tool", Some(Noted)),
            ] {
                let got = j.exec(Path::new(path), true).map(|(w, _)| w);
                assert_eq!(got, want, "{path}, local: {local}");
            }
        }
        // What may be run in one layer has to be in the other, and nothing
        // is both run and written but by cargo itself.
        let around = outer(&l);
        for (p, a) in inner(&l, false, &writes, &[]) {
            if a == Access::Run {
                assert!(around.contains(&(p.clone(), a)), "{}", p.display());
                assert!(!writes.iter().any(|w| w.starts_with(&p)), "{}", p.display());
            }
        }
    }

    #[test]
    fn the_projects_own_crates_read_it_but_not_its_secrets() {
        use Weight::*;
        for (path, write, want) in [
            ("/home/u/app/src/main.rs", false, None),
            ("/home/u/app", false, None),
            ("/home/u/app/.env", false, Some(Fails)),
            ("/home/u/.aws/credentials", false, Some(Fails)),
            ("/home/u/.cargo/registry/index/i/.cache/x", false, None),
            (
                "/home/u/.cargo/registry/index/i/.cache/x",
                true,
                Some(Fails),
            ),
            ("/home/u/.cargo/credentials.toml", false, Some(Fails)),
            ("/home/u/other/schema.json", false, Some(Noted)),
            // Generated code written into the source tree: refused, and
            // nothing to be alarmed about.
            ("/home/u/app/src/gen.rs", true, Some(Noted)),
            ("/home/u/app/.git/hooks/pre-commit", true, Some(Fails)),
            // `git status` and `git describe --dirty` try, and go on.
            ("/home/u/app/.git/index.lock", true, Some(Noted)),
            ("/home/u/app/.git/worktrees/x/index.lock", true, Some(Noted)),
            // In a hook of `git commit -a` or `git commit <file>`.
            ("/home/u/app/.git/index.lock.lock", true, Some(Noted)),
            (
                "/home/u/app/.git/next-index-12.lock.lock",
                true,
                Some(Noted),
            ),
            ("/home/u/app/.git/next-index-x.lock.lock", true, Some(Fails)),
            ("/home/u/app/.git/config.lock", true, Some(Fails)),
            ("/home/u/app/index.lock/.git/config", true, Some(Fails)),
            ("/home/u/.bashrc", true, Some(Fails)),
        ] {
            assert_eq!(judged(true, path, write, true), want, "{path}");
        }
    }

    #[test]
    fn writes_stay_in_the_crates_own_output() {
        use Weight::*;
        for (path, want) in [
            ("/home/u/app/target/debug/build/x-1/out/gen.rs", None),
            ("/home/u/app/target/giong-sandbox/p1/tmp/cc1.o", None),
            ("/dev/null", None),
            ("/dev/tty", None),
            ("/proc/12/fd/4", None),
            ("/proc/12/mem", Some(Noted)),
            ("/home/u/app/target/debug/deps/libc.so.6", Some(Fails)),
            ("/home/u/app/target/debug/build/y-2/out/x", Some(Fails)),
            ("/home/u/.cargo/registry/src/i/y/src/lib.rs", Some(Fails)),
            ("/home/u/app/src/main.rs", Some(Fails)),
            ("/home/u/app/.git/index.lock", Some(Fails)),
            // `cargo metadata` tries, and goes on: not told.
            ("/home/u/.cargo/.package-cache", None),
            ("/home/u/app/target/.rustc_info.json", None),
            ("/home/u/app/target/cxxbridge/rust/cxx.h", Some(Noted)),
            ("/home/u/app/target/debug/.rustc_info.json", Some(Fails)),
            ("/home/u/.cargo/bin/cargo", Some(Fails)),
            ("/tmp/x", Some(Noted)),
        ] {
            assert_eq!(judged(false, path, true, true), want, "{path}");
        }
    }

    /// A repository around the project and outside the home directory, as in
    /// a container: nothing else makes a write there a sign of anything.
    #[test]
    fn only_the_projects_own_crates_may_lock_the_index_of_a_repository() {
        use Weight::*;
        for (path, by_own, by_dependency) in [
            ("/srv/repo/.git/index.lock", Noted, Fails),
            ("/srv/repo/.git/hooks/pre-commit", Fails, Fails),
            ("/srv/repo/notes.txt", Noted, Noted),
        ] {
            for (local, want) in [(true, by_own), (false, by_dependency)] {
                let l = Layout {
                    local: vec!["/srv/repo/app".into()],
                    ..layout()
                };
                let got = judged_in(l, local, path, true, true);
                assert_eq!(got, Some(want), "{path}, local: {local}");
            }
        }
    }

    /// A `.env` is a link to one of them, the other is one of the directories
    /// that nobody looked through.
    #[test]
    fn what_is_shut_by_its_path_is_a_secret_under_any_name() {
        use Weight::*;
        let l = || Layout {
            home: "/home/u".into(),
            shut: vec!["/srv/app/conf/prod.toml".into(), "/usr".into()],
            local: vec!["/srv/app".into()],
            ..layout()
        };
        for local in [true, false] {
            let judged = |path: &str| judged_in(l(), local, path, false, true);
            assert_eq!(judged("/srv/app/conf/prod.toml"), Some(Fails), "{local}");
        }
        assert_eq!(judged_in(l(), true, "/srv/notes", false, true), Some(Noted));
        let whole = Judge {
            layout: &l(),
            rules: &inner(&l(), true, &[], &[]),
            local: true,
            private: Path::new("/tmp/x"),
            writes: &[],
            source: None,
            real: OnceCell::new(),
        };
        assert!(!whole.secret(Path::new("/usr")));
        let said = |path: &str| whole.open(Path::new(path), false, true).unwrap().1;
        let plain = "reading /srv/app/conf/prod.toml (a .env leads to it)";
        assert_eq!(said("/srv/app/conf/prod.toml"), plain);
        assert_eq!(said("/srv/app/.env"), "reading /srv/app/.env");
    }

    /// `git status` renews the time of the list that others build on, each time
    /// that it reads it.
    #[test]
    fn git_may_try_to_renew_its_list_of_files() {
        use Weight::*;
        let l = Layout {
            local: vec!["/srv/app".into()],
            ..layout()
        };
        let checkout = "/home/u/.cargo/git/checkouts/x-1/ab/.git/sharedindex.0a1b";
        for (what, path, by_own, by_dependency) in [
            (What::Times, "/srv/app/.git/sharedindex.0a1b", Noted, Fails),
            (What::Times, checkout, Noted, Noted),
            (What::Times, "/srv/app/.git/sharedindex.x", Fails, Fails),
            (What::Times, "/srv/app/.git/index", Fails, Fails),
            (What::Mode, "/srv/app/.git/sharedindex.0a1b", Fails, Fails),
        ] {
            for (local, want) in [(true, by_own), (false, by_dependency)] {
                let judge = Judge {
                    layout: &l,
                    rules: &inner(&l, local, &[], &[]),
                    local,
                    private: Path::new("/tmp/x"),
                    writes: &[],
                    source: None,
                    real: OnceCell::new(),
                };
                let got = judge.touch(what, Path::new(path)).map(|(w, _)| w);
                assert_eq!(got, Some(want), "{what:?} {path}, local: {local}");
            }
        }
    }

    /// Where `/` is the home directory, as for a container's user without a
    /// name, a file is nobody's secret for being in it.
    #[test]
    fn a_home_that_is_all_there_is_makes_nothing_a_secret() {
        use Weight::*;
        for (path, write, at_root, at_home) in [
            ("/etc/hosts", false, Noted, Noted),
            ("/var/tmp/probe", true, Noted, Noted),
            ("/home/u/notes", false, Noted, Fails),
            ("/home/u/.bashrc", true, Noted, Fails),
            ("/home/u/app/src/main.rs", false, Noted, Fails),
            ("/home/u/app/src/main.rs", true, Fails, Fails),
            ("/etc/shadow", false, Fails, Fails),
        ] {
            for (home, want) in [("/", at_root), ("/home/u", at_home)] {
                let l = Layout {
                    home: home.into(),
                    ..layout()
                };
                let got = judged_in(l, false, path, write, true);
                assert_eq!(got, Some(want), "{path}, home: {home}");
            }
        }
        // By name they are still.
        for path in ["/.ssh/id_rsa", "/.aws/credentials", "/.netrc"] {
            for local in [true, false] {
                let l = Layout {
                    home: "/".into(),
                    ..layout()
                };
                let got = judged_in(l, local, path, false, true);
                assert_eq!(got, Some(Fails), "{path}, local: {local}");
            }
        }
    }

    #[test]
    fn dot_dot_does_not_lead_out() {
        assert_eq!(
            plain(Path::new("/a/out/../../b/./c")),
            Path::new("/b/c").to_path_buf()
        );
    }

    #[test]
    fn what_a_shell_dropped_is_read_from_figures() {
        let text = |all: &str| -> String { all.bytes().map(|b| format!(" {b:02x}\n")).collect() };
        let pairs = |all: &str| -> Vec<(String, String)> {
            let string = |s: OsString| s.into_string().unwrap();
            left_out(&text(all))
                .into_iter()
                .map(|(k, v)| (string(k), string(v)))
                .collect()
        };
        let some = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert_eq!(
            pairs("CC_x-y=a\x01b=c\nA.B=\n"),
            [some("CC_x-y", "a\nb=c"), some("A.B", "")]
        );
        assert_eq!(pairs("=x\nno\n"), []);
        assert_eq!(left_out("?"), []);
        assert_eq!(left_out(""), []);
    }

    #[test]
    fn a_program_gets_a_home_of_its_own_and_no_wrapper() {
        let l = layout();
        let given = [
            ("HOME", "/home/u"),
            ("PATH", "/usr/bin"),
            ("SSH_AUTH_SOCK", "/run/x"),
            ("XDG_RUNTIME_DIR", "/run/user/1"),
            ("GITHUB_TOKEN", "x"),
            ("RUSTC_WRAPPER", "/giong"),
            ("RUSTDOC", "/giong-rustdoc"),
            (RUSTDOC, "/users-rustdoc"),
            (GIONG, "/giong"),
            (VAR, "{}"),
            (
                "LD_LIBRARY_PATH",
                "/home/u/app/target/debug/deps:/home/u/.rustup/lib::/home/u/app/target/x/out",
            ),
        ];
        let given = given
            .into_iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let mut got: Vec<(String, String)> = environment(given, &l, Path::new("/p"), true, true)
            .into_iter()
            .map(|(k, v)| (k.into_string().unwrap(), v.into_string().unwrap()))
            .collect();
        got.sort();
        let want = [
            ("CARGO_HOME", "/home/u/.cargo"),
            ("HOME", "/p/home"),
            ("LD_LIBRARY_PATH", "/home/u/.rustup/lib"),
            // Else it would be where the program is started.
            ("LLVM_PROFILE_FILE", "/p/tmp/%p.profraw"),
            ("PATH", "/usr/bin"),
            ("RUSTDOC", "/users-rustdoc"),
            ("RUSTUP_HOME", "/home/u/.rustup"),
            ("TEMP", "/p/tmp"),
            ("TMP", "/p/tmp"),
            ("TMPDIR", "/p/tmp"),
            ("npm_config_update_notifier", "false"),
        ];
        let want: Vec<(String, String)> = want
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(got, want);
    }

    /// The project of a container is in `/usr/src`, cargo's home in
    /// `/usr/local`, and every crate may read `/usr`.
    #[test]
    fn what_is_among_the_systems_files_stays_closed() {
        let dir = std::env::temp_dir().join(format!("giong-apart-{}", std::process::id()));
        for f in [
            "usr/bin/cc",
            "usr/local/bin/tool",
            "usr/local/cargo/bin/cargo",
            "usr/local/cargo/credentials.toml",
            "usr/local/cargo/config.toml",
            "usr/local/cargo/config.old",
            "usr/src/linux/a.h",
            "usr/src/app/.env",
            "usr/u/.ssh/key",
            "new/cargo/bin/cargo",
            "far/data",
        ] {
            let f = dir.join(f);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "").unwrap();
        }
        let dir = std::fs::canonicalize(dir).unwrap();
        let at = |p: &str| dir.join(p);
        std::os::unix::fs::symlink("usr/bin", at("bin")).unwrap();
        std::os::unix::fs::symlink("app", at("usr/src/link")).unwrap();
        std::os::unix::fs::symlink("../../far", at("usr/local/far")).unwrap();
        let l = |home: &str| Layout {
            home: at(home),
            cargo_home: at("usr/local/cargo"),
            local: vec![at("usr/src/app")],
            ..Layout::default()
        };
        let rules = |given: &str, l: &Layout, of_cargo: bool| {
            let given = vec![(at(given), Access::Run)];
            let mut all: Vec<(String, Access)> = around(given, l, of_cargo)
                .into_iter()
                .map(|(p, a)| (p.strip_prefix(&dir).unwrap().display().to_string(), a))
                .collect();
            all.sort_by(|a, b| a.0.cmp(&b.0));
            all
        };
        let given = |dir: &str, l: &Layout| rules(dir, l, false);
        let some = |list: &[&str], run: &[&str]| {
            let list = list.iter().map(|p| (p.to_string(), Access::List));
            let run = run.iter().map(|p| (p.to_string(), Access::Run));
            let mut all: Vec<_> = list.chain(run).collect();
            all.sort_by(|a, b| a.0.cmp(&b.0));
            all
        };
        let run = [
            "usr/bin",
            "usr/local/bin",
            "usr/local/cargo/bin",
            "usr/src/linux",
        ];
        let split = ["usr", "usr/local", "usr/local/cargo", "usr/src"];
        // Whose home is in there is in nobody's list of names either, but
        // for cargo's supervisors, who look here for what is to be given.
        let home_outside = given("usr", &l("elsewhere"));
        let home_inside = given("usr", &l("usr/u"));
        let of_cargo = rules("usr", &l("usr/u"), true);
        // A directory of its own is given as it is, and the project's to
        // nobody by this way.
        let own = ["bin", "usr/src/linux", "usr/src/app"].map(|d| given(d, &l("usr/u")));
        // Cargo's home has no token yet: one may come while the build runs.
        let mut new = l("elsewhere");
        new.cargo_home = at("new/cargo");
        let no_token = given("new", &new);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(home_outside, some(&split, &[&run[..], &["usr/u"]].concat()));
        assert_eq!(home_inside, some(&split[1..], &run));
        assert_eq!(of_cargo, some(&split, &run));
        assert_eq!(no_token, some(&["new", "new/cargo"], &["new/cargo/bin"]));
        assert_eq!(
            own,
            [some(&[], &["bin"]), some(&[], &["usr/src/linux"]), vec![]]
        );
        // And that of a container's user without a name is no one's.
        let l = l("/");
        assert_eq!(
            Layout {
                home: "/".into(),
                ..l
            }
            .users_home(),
            None
        );
    }

    #[test]
    fn tools_find_their_settings_and_nothing_else_in_etc() {
        let of = |name: &str| {
            let is = |e: &&str| match e.strip_suffix('*') {
                Some(begins) => name.starts_with(begins),
                None => *e == name,
            };
            ETC.iter().any(is)
        };
        for name in [
            "java-21-openjdk",
            "python3.12",
            "python3",
            "fonts",
            "passwd",
        ] {
            assert!(of(name), "{name}");
        }
        for name in ["shadow", "gshadow", "ssh", "sudoers", "php", "wireguard"] {
            assert!(!of(name), "{name}");
        }
        let there: Vec<PathBuf> = etc().collect();
        assert!(there.contains(&"/etc/passwd".into()));
        for e in std::fs::read_dir("/etc").unwrap().flatten() {
            let has = there.contains(&e.path());
            assert_eq!(has, of(&e.file_name().to_string_lossy()), "{e:?}");
        }
        assert!(!there.iter().any(|p| p.to_string_lossy().contains('*')));
        assert!(!there.contains(&"/etc/shadow".into()));
    }

    /// rustup opens the directory that a toolchain is in. With the project or
    /// the home in it as well, its names are for cargo's rustup alone.
    #[test]
    fn who_may_list_what_is_around_a_toolchain() {
        let may = |dir: &str| {
            let l = Layout {
                around_toolchain: Some(dir.into()),
                ..layout()
            };
            let rules = [outer(&l), inner(&l, false, &[], &[])];
            rules.map(|r| r.contains(&(dir.into(), Access::List)))
        };
        for beside in ["/opt/rust", "/home/u/toolchains"] {
            assert_eq!(may(beside), [true, true], "{beside}");
        }
        for around in ["/home/u", "/home"] {
            assert_eq!(may(around), [true, false], "{around}");
        }
    }

    /// git looks for a repository in all directories above, and for a crate of
    /// somebody else's what is above it is the user's.
    #[test]
    fn git_does_not_look_above_somebody_elses_crate() {
        let given = [(CEILINGS, "/mine"), (COVERAGE, "/home/u/app/cov/%p")];
        let of = |local: bool| {
            let given = given.map(|(k, v)| (k.into(), v.into())).into_iter();
            let got = environment(given, &layout(), Path::new("/p"), local, true);
            [CEILINGS, COVERAGE].map(|name| {
                let mut all = got.iter().filter(|(k, _)| k == name);
                let one = all.next().map(|(_, v)| v.to_str().unwrap().to_string());
                assert_eq!(all.count(), 0);
                one.unwrap()
            })
        };
        // What was compiled for coverage has a place for its counts.
        assert_eq!(of(true), ["/mine", "/p/tmp/%p.profraw"]);
        let ceilings = "/home/u/.cargo/registry/src:/home/u/.cargo/git/checkouts:\
                        /home/u/app/vendor:/home/u/app/target:/home/u/app/target:/mine";
        assert_eq!(of(false), [ceilings, "/p/tmp/%p.profraw"]);
    }

    /// What a build script sets for the compiler of its crate is no secret of
    /// the user's, whatever it is called. But a function of the user's shell
    /// is none that a script can set.
    #[test]
    fn what_a_build_script_sets_is_not_hidden() {
        let l = Layout {
            set: vec!["AUTH_URL".into(), "GREETING".into()],
            ..layout()
        };
        for (l, hidden) in [(&l, false), (&layout(), true)] {
            assert_eq!(
                hides("AUTH_URL", "https://example.org/login", l, true),
                hidden
            );
            assert_eq!(hides("GREETING", "hello", l, false), hidden);
            assert!(hides("API_TOKEN", "x", l, true));
        }
    }

    /// Some build scripts write it down (`built`) or run it.
    #[test]
    fn a_build_script_gets_the_rustdoc_that_cargo_would_name() {
        let toolchains = "/home/u/.rustup/toolchains";
        let (rustc, rustdoc) = ["rustc", "rustdoc"]
            .map(|p| format!("{toolchains}/stable/bin/{p}"))
            .into();
        let named = |given: &[(&str, &str)]| {
            let given = given.iter().map(|(k, v)| (k.into(), v.into()));
            let given = given.chain([("RUSTDOC".into(), "/giong-rustdoc".into())]);
            let got = environment(given, &layout(), Path::new("/p"), false, true);
            let mut got = got.into_iter().filter(|(k, _)| k == "RUSTDOC");
            got.next().map(|(_, v)| v.into_string().unwrap())
        };
        let stable = ("RUSTUP_TOOLCHAIN", "stable");
        for (given, want) in [
            (vec![("RUSTC", &*rustc), stable], Some(&*rustdoc)),
            (vec![("RUSTC", "rustc"), stable], Some("rustdoc")),
            (vec![("RUSTC", "/usr/bin/rustc")], Some("rustdoc")),
            (vec![("RUSTC", &rustc), stable, (RUSTDOC, "x")], Some("x")),
            // A compiler.
            (vec![stable], None),
        ] {
            assert_eq!(named(&given).as_deref(), want, "{given:?}");
        }
    }

    /// git ends when it may not read the machine's settings, so who may not
    /// is told that there are none.
    #[test]
    fn git_has_the_settings_of_the_machine_or_none() {
        for local in [true, false] {
            let given = [("GIT_CONFIG_GLOBAL".into(), "/home/u/git".into())];
            let given = given.into_iter();
            let got = environment(given, &layout(), Path::new("/p"), local, true);
            assert!(got.iter().all(|(k, _)| k != "GIT_CONFIG_GLOBAL"));
            let none = got
                .iter()
                .any(|(k, v)| k == "GIT_CONFIG_NOSYSTEM" && v == "1");
            let read = judged(local, "/etc/gitconfig", false, true).is_none();
            assert_eq!((none, read), (!local, local));
        }
    }

    /// cargo's `build.build-dir` can be another place than the target
    /// directory, and crates write to both.
    #[test]
    fn no_library_is_looked_for_where_crates_write() {
        let l = Layout {
            build_dir: "/home/u/build".into(),
            ..layout()
        };
        let path = |given: &str| {
            let given = [(LIBRARIES.into(), given.into())];
            environment(given.into_iter(), &l, Path::new("/p"), true, true)
                .into_iter()
                .find(|(k, _)| k == LIBRARIES)
                .map(|(_, v)| v.into_string().unwrap())
        };
        for (given, kept) in [
            ("/home/u/build/debug/deps:/usr/x", Some("/usr/x")),
            ("/home/u/app/target/debug:/usr/x", Some("/usr/x")),
            ("/usr/../home/u/build/x:/usr/x", Some("/usr/x")),
            ("/usr/x::lib:.:/usr/y", Some("/usr/x:/usr/y")),
            // Only a name that starts the same.
            ("/home/u/building", Some("/home/u/building")),
            ("/home/u/build:", None),
            ("", None),
        ] {
            assert_eq!(path(given).as_deref(), kept, "{given}");
        }
    }

    /// giong starts in the source of the crate whose compiler or build script
    /// it is around: nothing there may be a library for it.
    #[test]
    fn no_library_for_giong_is_looked_for_in_a_crate() {
        let l = layout();
        for (name, given, kept) in [
            (
                LIBRARIES,
                "/usr/x::lib:.;y;/usr/z",
                "/usr/x:/w/lib:/w/.:/w/y:/usr/z",
            ),
            (
                LIBRARIES,
                "/home/u/app/target/x;/home/u/app/lib/../target",
                "",
            ),
            (LIBRARIES, "/usr/my lib", "/usr/my lib"),
            (
                "LD_PRELOAD",
                "./a.so lib/b.so:/usr/c.so",
                "/w/./a.so:/w/lib/b.so:/usr/c.so",
            ),
            // By its name: looked for in the directories.
            ("LD_PRELOAD", "libjemalloc.so.2", "libjemalloc.so.2"),
            (
                "LD_PRELOAD",
                "/home/u/app/target/debug/libx.so /usr/c.so",
                "/usr/c.so",
            ),
            (
                "LD_AUDIT",
                "a/b.so:/usr/my lib.so",
                "/w/a/b.so:/usr/my lib.so",
            ),
            ("LD_AUDIT", ":", ""),
            (
                "GCONV_PATH",
                "gconv:/usr/g:target/x",
                "/w/gconv:/usr/g:/w/target/x",
            ),
            ("GCONV_PATH", "/home/u/app/target/g", ""),
            ("LOCPATH", "locale", "/w/locale"),
        ] {
            let got = for_loader(name, given.as_ref(), "/w".as_ref(), &l).unwrap_or_default();
            assert_eq!(got, kept, "{name}={given}");
        }
        // It would be two.
        for (name, dir) in [(LIBRARIES, "/a;b"), ("LD_PRELOAD", "/a b")] {
            assert_eq!(for_loader(name, "c/d".as_ref(), dir.as_ref(), &l), None);
        }
        assert_eq!(for_loader(LIBRARIES, "x".as_ref(), "".as_ref(), &l), None);
    }

    #[test]
    fn a_tree_is_given_whole_unless_it_holds_a_secret() {
        let root = std::env::temp_dir().join(format!("giong-readable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for f in [
            "a/src/lib.rs",
            "a/Cargo.toml",
            "ws/Cargo.toml",
            "ws/.env.example",
            "ws/docs/x.md",
            "ws/one/.env.local",
            "ws/one/src/main.rs",
            "ws/one/.giong/record.json",
            "ws/two/src/lib.rs",
            "ci/src/main.rs",
            "ci/.cargo/credentials.toml",
            "ci/.cargo/config.toml",
            "ci/.cargo/registry/src/x/build.rs",
            "deep/src/main.rs",
            "deep/.cache/other/x",
            "deep/.cache/cargo/credentials",
        ] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        let look_with = |d: &str, cargo_home: &str| {
            let d = root.join(d);
            let (shut, all) = secrets_in(&d, &BTreeSet::new(), &mut 100);
            assert!(all);
            let (mut lists, mut reads) = (Vec::new(), Vec::new());
            let cargo_home = root.join(cargo_home);
            readable(&d, &shut, &cargo_home, &mut lists, &mut reads);
            let names = |v: Vec<PathBuf>| -> Vec<String> {
                v.iter()
                    .map(|p| p.strip_prefix(&root).unwrap().display().to_string())
                    .collect()
            };
            (names(lists), names(reads))
        };
        let look = |d: &str| look_with(d, "elsewhere");
        assert_eq!(look("a"), (vec![], vec!["a".to_string()]));
        let (lists, reads) = look("ws");
        assert_eq!(lists, ["ws", "ws/one"]);
        assert_eq!(
            reads,
            [
                "ws/.env.example",
                "ws/Cargo.toml",
                "ws/docs",
                "ws/one/src",
                "ws/two"
            ]
        );
        // cargo's home in the project has rules of its own.
        let all = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(look("ci"), (vec![], all(&["ci"])));
        let ci = look_with("ci", "ci/.cargo");
        assert_eq!(ci, (all(&["ci"]), all(&["ci/src"])));
        let deep = look_with("deep", "deep/.cache/cargo");
        let reads = all(&["deep/.cache/other", "deep/src"]);
        assert_eq!(deep, (all(&["deep", "deep/.cache"]), reads));
        // Or is the project.
        let (_, reads) = look_with("ci/.cargo", "ci/.cargo");
        assert_eq!(reads, ["ci/.cargo/registry"]);

        // However deep one is, but not in what others made, and as far as the
        // number of names goes.
        for f in [
            "web/api/v1/.env",
            "web/api/v1/x.js",
            "web/node_modules/x/.env",
            "web/target/CACHEDIR.TAG",
            "web/target/debug/.env",
            "web/.git/x/.env",
        ] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        let web = root.join("web");
        let found = |left: &mut usize| secrets_in(&web, &BTreeSet::new(), left);
        assert_eq!(found(&mut 50), (vec![web.join("api/v1/.env")], true));
        let api = web.join("api");
        let beside = secrets_in(&web, &BTreeSet::from([&*api]), &mut 50);
        assert_eq!(beside, (vec![], true));
        assert_eq!(found(&mut 3), (vec![], false));
        // A name that is not UTF-8 stays closed, where names are given.
        use std::os::unix::ffi::OsStrExt;
        let odd = web.join("api/v1").join(OsStr::from_bytes(b"caf\xe9"));
        std::fs::write(&odd, "").unwrap();
        let (lists, reads) = look("web/api");
        assert_eq!(lists, ["web/api", "web/api/v1"]);
        assert_eq!(reads, ["web/api/v1/x.js"]);
        let (mut lists, mut reads) = (Vec::new(), Vec::new());
        let shut = [web.join("api")];
        readable(&web, &shut, &odd, &mut lists, &mut reads);
        assert!(!reads.iter().any(|r| r.starts_with(web.join("api"))));
        assert_eq!((lists, reads.len()), (vec![web.clone()], 3));
        let _ = std::fs::remove_dir_all(&root);
    }
}
