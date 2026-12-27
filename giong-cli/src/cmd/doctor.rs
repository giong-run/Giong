//! `giong doctor`: is this machine and this project ready for giong?
//!
//! The checks are the facts of docs/DEPLOYMENT.md turned into code: the Rust
//! version, a linker, the kernel and io_uring, the locked-memory and
//! open-files limits, a container's seccomp profile; and in a project, crates
//! that need Tokio, the dev profile, `.env` against `.env.example`, a port that
//! is taken, the disk the builds use, and the giong release the project is on
//! against the newest one ([`giong_versions`]).

use std::net::TcpListener;
use std::path::{Path, PathBuf};

use giong_json::json;

use super::Command;
use crate::args::{Args, Flag, Kind};
use crate::buildbox::Switch;
use crate::code::Code;
use crate::dotenv;
use crate::host::{self, Version};
use crate::project::Project;
use crate::report::{Edit, Failure, Finding, Report, Severity};
use crate::versions;

pub const COMMAND: Command = Command {
    name: "doctor",
    summary: "check that this machine and project are ready for giong",
    usage: "giong doctor [--machine] [--offline]\n\n\
            Checks the Rust toolchain, the linker, the kernel and io_uring, the locked-memory and \
            open-files limits, a container's seccomp profile and whether the build sandbox \
            (giong check --sandbox) works; inside a project also crates that \
            need Tokio, the dev profile, .env against .env.example, the port the service uses and \
            the disk its builds take, and whether its giong crates are on one release and on the \
            newest one (asked of crates.io through cargo, at most once a day; --offline skips it). \
            Every problem comes with its code and its fix. Exit status 1 when one is an error.",
    flags: &[
        Flag {
            name: "machine",
            kind: Kind::Switch,
            help: "check only the machine, not the project in this directory",
        },
        Flag {
            name: "offline",
            kind: Kind::Switch,
            help: "do not ask crates.io for the newest giong release",
        },
    ],
    max_words: 0,
    run,
};

/// The oldest Rust the giong crates build with.
pub const MSRV: Version = Version(1, 80, 0);
/// giong-quic, and HTTP/3 in giong-http.
pub const MSRV_QUIC: Version = Version(1, 85, 0);

/// Crates that need the Tokio runtime, with the giong crate that replaces them.
pub const TOKIO_CRATES: &[(&str, &str)] = &[
    ("tokio", "giong (runtime, net, fs, time, sync)"),
    ("sqlx", "giong-postgres or giong-mysql"),
    ("tokio-postgres", "giong-postgres"),
    ("deadpool-postgres", "giong-postgres's Pool"),
    (
        "bb8",
        "the per-worker Pool of giong-postgres, giong-mysql or giong-redis",
    ),
    ("mysql_async", "giong-mysql"),
    ("reqwest", "giong-http's client (feature `client`)"),
    ("hyper-util", "giong-http"),
    ("axum", "giong-web"),
    ("warp", "giong-web"),
    ("actix-web", "giong-web"),
    ("poem", "giong-web"),
    ("salvo", "giong-web"),
    ("rocket", "giong-web"),
    ("tonic", "giong-grpc"),
    ("tokio-rustls", "giong-tls"),
    ("quinn", "giong-quic"),
    ("async-std", "giong"),
    ("smol", "giong"),
];

fn run(args: &Args) -> Result<Report, Failure> {
    let mut r = Report::new("doctor");
    machine(&mut r);
    if !args.has("machine") {
        match Project::here() {
            Ok(project) => {
                build_sandbox(Some((args, &project)), &mut r);
                project_checks(&project, &mut r);
                giong_versions(&project, args.has("offline"), &mut r);
            }
            // Outside a project there is nothing to check; a project cargo
            // cannot read is the first thing to fix.
            Err(f) if f.code == Code::NOT_A_PROJECT => {
                r.data("project", json!(null));
                build_sandbox(None, &mut r);
            }
            Err(f) => {
                r.data("project", json!(null));
                r.push(Finding::new(f.code, Severity::Error, f.what).fix(f.fix));
            }
        }
    } else {
        build_sandbox(None, &mut r);
    }
    let errors = r
        .findings()
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .count();
    let warnings = r
        .findings()
        .iter()
        .filter(|f| f.severity == Severity::Warning)
        .count();
    r.line(checked(&r));
    r.line(if errors + warnings == 0 {
        "Everything giong needs is here.".to_string()
    } else {
        format!(
            "{errors} {}, {warnings} {}:",
            if errors == 1 { "error" } else { "errors" },
            if warnings == 1 { "warning" } else { "warnings" }
        )
    });
    Ok(r)
}

/// Where every build would fail over the build sandbox: it is asked for and
/// does not work here, or what asks for it says neither on nor off.
fn build_sandbox(project: Option<(&Args, &Project)>, r: &mut Report) {
    let switch = match project {
        Some((args, p)) => Switch::of(args, p, &[]),
        None => Switch::of_the_machine(),
    };
    let dir = project.map(|(_, p)| &*p.root);
    if let Err(f) = switch.and_then(|s| crate::buildbox::can(dir, &s)) {
        r.push(Finding::new(f.code, Severity::Error, f.what).fix(f.fix));
    }
}

/// One line for people saying what was checked, from the report's data:
/// the same facts the JSON document has.
fn checked(r: &Report) -> String {
    let get = |k: &str| r.data_value(k).cloned().unwrap_or(giong_json::Value::Null);
    let mut parts = Vec::new();
    if let Some(v) = get("rustc").as_str() {
        parts.push(format!("Rust {v}"));
    }
    let mut system = get("os").as_str().unwrap_or("").to_string();
    if let Some(k) = get("kernel").as_str() {
        system += &format!(" {k}");
    }
    if let Some(a) = get("arch").as_str() {
        system += &format!(" {a}");
    }
    if let Some(d) = get("driver").as_str() {
        system += &format!(" ({d} driver)");
    }
    parts.push(system.trim().to_string());
    if let Some(n) = get("cpus").as_u64() {
        parts.push(format!("{n} CPUs"));
    }
    let files = get("open_files_limit");
    if let Some(hard) = files["hard"].as_u64() {
        parts.push(format!("open files {hard} (hard limit)"));
    } else if let Some(soft) = files["soft"].as_u64() {
        parts.push(format!("open files {soft}"));
    }
    let sandbox = get("build_sandbox");
    if sandbox["works"] == true {
        parts.push("the build sandbox works".into());
    } else if let (Some("linux"), Some(why)) = (get("os").as_str(), sandbox["why"].as_str()) {
        parts.push(format!("no build sandbox ({why})"));
    }
    let mut line = format!("Checked: {}", parts.join(", "));
    if let Some(p) = get("project").as_str() {
        line += &format!("; project {p}");
        let giong = get("giong");
        let mut versions: Vec<&str> = giong["locked"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
            .filter_map(|v| v.as_str())
            .collect();
        versions.sort_unstable();
        versions.dedup();
        if !versions.is_empty() {
            line += &format!(" on giong {}", versions.join(", "));
            if let Some(l) = giong["latest"].as_str() {
                line += &format!(" (newest {l})");
            }
        }
    }
    line + "."
}

fn machine(r: &mut Report) {
    r.data("os", json!(std::env::consts::OS));
    r.data("arch", json!(std::env::consts::ARCH));
    r.data("cpus", json!(host::cpus()));
    let sandbox = crate::buildbox::works(None);
    r.data(
        "build_sandbox",
        json!({"works": sandbox.is_ok(), "why": sandbox.err()}),
    );

    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    match host::run(std::process::Command::new(&rustc).arg("--version"))
        .map(|out| host::parse_version(&out))
    {
        Err(host::ToolError::Missing(_)) => r.push(
            Finding::new(Code::CARGO_FAILED, Severity::Error, "rustc was not found")
                .detail("giong needs the Rust toolchain on the PATH")
                .fix("install Rust with rustup (https://rustup.rs) and open a new terminal"),
        ),
        Err(host::ToolError::Failed(stderr)) => r.push(
            Finding::new(
                Code::CARGO_FAILED,
                Severity::Error,
                "rustc is installed but fails",
            )
            .detail(stderr)
            .fix("rustup default stable picks a toolchain; rustup update repairs one"),
        ),
        Err(host::ToolError::TimedOut) => r.push(
            Finding::new(
                Code::CARGO_FAILED,
                Severity::Error,
                "rustc --version did not answer within 20 seconds",
            )
            .detail("another rustup may hold its lock while it downloads a toolchain")
            .fix("wait for the other rustup or cargo to finish, then run giong doctor again"),
        ),
        Ok(None) => r.push(
            Finding::new(
                Code::CARGO_FAILED,
                Severity::Warning,
                "rustc printed no version",
            )
            .fix("check what rustc --version prints"),
        ),
        Ok(Some(v)) => {
            r.data("rustc", json!(v.to_string()));
            if v < MSRV {
                r.push(rust_too_old(v, MSRV, "the giong crates"));
            }
        }
    }

    // macOS's /usr/bin/cc is a shim that exists without the Command Line
    // Tools: it must also succeed.
    if cfg!(unix) && host::output("cc", &["--version"]).is_none() {
        r.push(
            Finding::new(Code::NO_LINKER, Severity::Error, "no C linker (cc) found")
                .detail("Rust links binaries with the system's cc")
                .fix(if cfg!(target_os = "macos") {
                    "xcode-select --install"
                } else {
                    "install build-essential (Debian, Ubuntu) or gcc (Fedora, Arch)"
                }),
        );
    }

    let driver = if cfg!(target_os = "linux") {
        linux(r)
    } else if cfg!(target_os = "macos") {
        macos(r);
        "kqueue"
    } else if cfg!(windows) {
        // Every crate builds on Windows since 1.5 (the projects giong new
        // writes are built and tested there in CI): the key stays, false.
        r.data("windows_runtime_only", json!(false));
        "iocp"
    } else {
        "unsupported"
    };
    r.data("driver", json!(driver));
}

/// The Linux checks; returns the driver a worker would most likely get.
fn linux(r: &mut Report) -> &'static str {
    let kernel = host::kernel_version();
    r.data("kernel", json!(kernel.map(|k| k.to_string())));
    let mut uring = true;
    if let Some(k) = kernel {
        if k < Version(6, 0, 0) {
            uring = false;
            r.push(
                Finding::new(
                    Code::runtime(2, "the kernel is too old"),
                    Severity::Warning,
                    format!("Linux {k} has no io_uring giong can use: workers run on epoll"),
                )
                .detail("giong's io_uring driver needs Linux 6.0 or newer")
                .fix("run a 6.x kernel for io_uring (epoll works, about 10% slower)"),
            );
        }
    }
    match host::io_uring_disabled() {
        Some(2) => {
            uring = false;
            r.push(
                Finding::new(
                    Code::runtime(1, "io_uring is not available"),
                    Severity::Warning,
                    "io_uring is turned off on this machine (kernel.io_uring_disabled = 2)",
                )
                .detail("giong falls back to its epoll driver")
                .fix("sysctl -w kernel.io_uring_disabled=0 (as root) to allow it"),
            );
        }
        Some(1) => r.push(
            Finding::new(
                Code::runtime(1, "io_uring is not available"),
                Severity::Info,
                "io_uring is limited to privileged processes and one group (kernel.io_uring_disabled = 1)",
            )
            .detail("an unprivileged service outside kernel.io_uring_group runs on epoll")
            .fix("put the service's user in the group named by kernel.io_uring_group, or set the sysctl to 0"),
        ),
        _ => {}
    }
    if host::in_container() && host::seccomp() == Some(2) {
        uring = false;
        r.push(
            Finding::new(
                Code::DOCKER_SECCOMP,
                Severity::Warning,
                "this container's seccomp filter probably blocks io_uring",
            )
            .detail("Docker's and Kubernetes' default profiles do; giong then uses epoll")
            .fix("run with giong-seccomp.json (docs/DEPLOYMENT.md, Docker), or accept epoll for development"),
        );
    }
    if let Some(k) = kernel {
        if uring && counts_rings_as_locked(k) && !host::is_root_outside_container() {
            let need = 150 * 1024 * host::cpus() as u64;
            if let Some(l) = host::limit("Max locked memory") {
                if let Some(soft) = l.soft.filter(|&s| s < need) {
                    r.push(
                        Finding::new(
                            Code::runtime(10, "the locked-memory limit is used up"),
                            Severity::Warning,
                            format!(
                                "the locked-memory limit ({} KiB) holds {} of {} workers",
                                soft / 1024,
                                soft / (150 * 1024),
                                host::cpus()
                            ),
                        )
                        .detail(format!(
                            "Linux {k} counts each io_uring ring (about 150 KiB) against ulimit -l; \
                             workers past the limit run on epoll (GIONG-E0010)"
                        ))
                        .fix("raise it: LimitMEMLOCK=infinity (systemd), --ulimit memlock=-1:-1 (Docker), or ulimit -l unlimited"),
                    );
                }
            }
        }
    }
    if let Some(l) = host::limit("Max open files") {
        r.data("open_files_limit", json!({"soft": l.soft, "hard": l.hard}));
        // The runtime raises the soft limit to the hard one; the hard one counts.
        if let Some(hard) = l.hard.filter(|&h| h < 65_536) {
            r.push(
                Finding::new(
                    Code::OPEN_FILES_LIMIT,
                    Severity::Warning,
                    format!("the open-files limit is {hard}: at most about {hard} connections"),
                )
                .detail("each connection, file and pipe takes one descriptor; giong raises the soft limit to the hard one")
                .fix("raise the hard limit: LimitNOFILE=1048576 (systemd), --ulimit nofile=1048576 (Docker)"),
            );
        }
    }
    if uring {
        "io_uring"
    } else {
        "epoll"
    }
}

/// Linux 6.14 to 7.2 count rings against `RLIMIT_MEMLOCK`; 6.18 stopped at 6.18.58.
pub fn counts_rings_as_locked(k: Version) -> bool {
    k >= Version(6, 14, 0) && k < Version(7, 3, 0) && !(k.0 == 6 && k.1 == 18 && k.2 >= 58)
}

fn macos(r: &mut Report) {
    let limit = |flag: &str| -> Option<Option<u64>> {
        let out = host::output("sh", &["-c", &format!("ulimit {flag}")])?;
        match out.trim() {
            "unlimited" => Some(None),
            n => n.parse().ok().map(Some),
        }
    };
    let (Some(soft), hard) = (limit("-Sn"), limit("-Hn")) else {
        return;
    };
    // The same shape as on Linux: agents read data, not the text.
    r.data(
        "open_files_limit",
        json!({"soft": soft, "hard": hard.unwrap_or(None)}),
    );
    if let Some(soft) = soft.filter(|&n| n < 10_240) {
        r.push(
            Finding::new(
                Code::OPEN_FILES_LIMIT,
                Severity::Info,
                format!("the open-files limit of this shell is {soft}"),
            )
            .detail("on macOS giong does not raise it; a load test past it fails with EMFILE")
            .fix("ulimit -n 10240 in the terminal that runs the service"),
        );
    }
}

fn rust_too_old(v: Version, need: Version, who: &str) -> Finding {
    Finding::new(
        Code::RUST_TOO_OLD,
        Severity::Error,
        format!("Rust {v} is older than {need}, which {who} need"),
    )
    .detail(format!("rustc on the PATH is {v}"))
    .fix("rustup update stable")
}

/// A dependency a package of the project runs with (not a dev- or
/// build-dependency).
struct Dependency {
    name: String,
    /// What its line in Cargo.toml begins with: `rt` for
    /// `rt = { package = "tokio" }`.
    key: String,
    features: Vec<String>,
    /// The Cargo.toml it is in, relative to the project.
    manifest: String,
}

fn normal_dependencies(p: &Project) -> Vec<Dependency> {
    let mut deps = Vec::new();
    for pkg in p.packages() {
        let manifest = pkg["manifest_path"]
            .as_str()
            .map(|m| {
                Path::new(m)
                    .strip_prefix(&p.root)
                    .map(|r| r.display().to_string())
                    .unwrap_or_else(|_| m.to_string())
            })
            .unwrap_or_else(|| "Cargo.toml".into());
        for d in pkg["dependencies"].as_array().into_iter().flatten() {
            if d["kind"].is_null() || d["kind"] == "normal" {
                let name = d["name"].as_str().unwrap_or("").to_string();
                deps.push(Dependency {
                    key: d["rename"].as_str().unwrap_or(&name).to_string(),
                    name,
                    features: d["features"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|f| f.as_str().map(String::from))
                        .collect(),
                    manifest: manifest.clone(),
                });
            }
        }
    }
    deps
}

/// The dependencies that need the Tokio runtime ([`TOKIO_CRATES`]), each
/// with its place in Cargo.toml: for `giong doctor` and `giong check`.
pub fn tokio_findings(p: &Project) -> Vec<Finding> {
    let deps = normal_dependencies(p);
    let mut found = Vec::new();
    for (name, replacement) in TOKIO_CRATES {
        let mut seen = std::collections::HashSet::new();
        for d in &deps {
            if d.name != *name
                || !needs_tokio_runtime(&d.name, &d.features)
                || !seen.insert(&d.manifest)
            {
                continue;
            }
            let text = std::fs::read_to_string(p.root.join(&d.manifest)).unwrap_or_default();
            let (line, col) = find_line(&text, &d.key);
            found.push(
                Finding::new(
                    Code::TOKIO_CRATE,
                    Severity::Warning,
                    format!("{name} needs the Tokio runtime"),
                )
                .detail(format!(
                    "on a giong worker it panics with \"there is no reactor running\"; the giong \
                     crate for the job is {replacement}"
                ))
                .fix(format!("replace {name} with {replacement}"))
                .at(d.manifest.clone(), line, col),
            );
        }
    }
    found
}

fn project_checks(p: &Project, r: &mut Report) {
    r.data("project", json!(p.root.display().to_string()));
    for f in tokio_findings(p) {
        r.push(f);
    }
    let deps = normal_dependencies(p);
    let quic = deps.iter().any(|d| {
        d.name == "giong-quic"
            || (d.name == "giong-http"
                && d.features
                    .iter()
                    .any(|f| f == "http3" || f == "unstable-http3"))
    });
    if quic {
        if let Some(v) = host::rustc_version().filter(|v| *v < MSRV_QUIC) {
            r.push(rust_too_old(v, MSRV_QUIC, "giong-quic and HTTP/3"));
        }
    }
    if !debug_set_elsewhere(&p.root) {
        if let Some(f) = dev_profile_finding(&p.manifest()) {
            r.push(f);
        }
    }
    env_checks(&p.settings_here(), r);
    let bytes = dir_size(&p.target_dir);
    r.data("target_dir", json!(p.target_dir.display().to_string()));
    r.data("target_bytes", json!(bytes));
    if bytes > 10 * (1 << 30) {
        r.push(
            Finding::new(
                Code::DISK_USED,
                Severity::Warning,
                format!("{} holds {:.1} GiB of builds", p.target_dir.display(), bytes as f64 / (1u64 << 30) as f64),
            )
            .detail("cargo never removes old builds; each toolchain update and changed dependency leaves the old ones")
            .fix("giong clean; giong cache share ~/code keeps one copy of each dependency build for all your projects"),
        );
    }
}

/// The giong crates in Cargo.lock: on one release (GIONG-E5091), on the
/// newest one (GIONG-E5090), and this command against the newest
/// (GIONG-E5092). Asks crates.io only for a project that locks giong crates
/// from a registry, at most once a day, and never with `--offline`.
fn giong_versions(p: &Project, offline: bool, r: &mut Report) {
    let Ok(text) = std::fs::read_to_string(p.root.join("Cargo.lock")) else {
        return;
    };
    let lock = versions::parse_lock(&text);
    let giong = versions::giong_from_registry(&lock);
    if giong.is_empty() {
        return;
    }
    let mut locked = giong_json::Map::new();
    for c in &giong {
        locked.insert(c.name.clone(), json!(c.version.to_string()));
    }
    let newest_locked = giong.iter().map(|c| c.version).max().expect("not empty");
    let oldest = giong.iter().min_by_key(|c| c.version).expect("not empty");
    if oldest.version != newest_locked {
        let list: Vec<String> = giong
            .iter()
            .map(|c| format!("{} {}", c.name, c.version))
            .collect();
        let twice: Vec<&str> = giong
            .iter()
            .filter(|c| giong.iter().filter(|o| o.name == c.name).count() > 1)
            .map(|c| c.name.as_str())
            .collect();
        let mut detail = format!(
            "The giong crates are released together and meant to be used at one version; this \
             lock has {}.",
            list.join(", ")
        );
        if let Some(name) = twice.first() {
            detail.push_str(&format!(
                " {name} is there twice: another crate asks for the old one (cargo tree -i \
                 {name}@{} shows which).",
                oldest.version
            ));
        }
        r.push(
            Finding::new(
                Code::GIONG_MIXED,
                Severity::Warning,
                format!(
                    "the project's giong crates are on different releases ({} to {newest_locked})",
                    oldest.version
                ),
            )
            .detail(detail)
            .fix(
                "giong upgrade moves every giong crate to one release (giong upgrade --dry-run \
                 shows the edits first)",
            )
            .at("Cargo.lock", oldest.line, 1),
        );
    }
    let latest = if offline {
        Err("--offline".to_string())
    } else {
        versions::latest(true)
    };
    let cli = versions::cli();
    match &latest {
        Ok(l) => {
            if oldest.version < l.version {
                r.push(
                    Finding::new(
                        Code::GIONG_OUTDATED,
                        Severity::Warning,
                        format!(
                            "the project is on giong {}; giong {} is out",
                            oldest.version, l.version
                        ),
                    )
                    .detail(format!(
                        "Releases within 1.x only add (docs/STABILITY.md), so moving up keeps the \
                         code building; each one brings the fixes listed in its CHANGELOG ({}).",
                        changelog_url(l.version)
                    ))
                    .fix("giong upgrade (giong upgrade --dry-run shows the edits first)")
                    .at("Cargo.lock", oldest.line, 1),
                );
            }
            if cli < l.version {
                r.push(
                    Finding::new(
                        Code::CLI_OUTDATED,
                        Severity::Warning,
                        format!("this giong command is {cli}; giong {} is out", l.version),
                    )
                    .detail(
                        "The command writes agent files, templates and checks for its own \
                         release; an older one does not know what the newer crates offer.",
                    )
                    .fix("giong upgrade --self"),
                );
            }
        }
        Err(why) => r.line(format!(
            "The newest giong release was not looked up ({why})."
        )),
    }
    r.data(
        "giong",
        json!({
            "locked": locked,
            "cli": cli.to_string(),
            "latest": latest.as_ref().ok().map(|l| l.version.to_string()),
            "latest_from": latest.as_ref().ok().map(|l| l.from),
            "latest_unknown": latest.as_ref().err(),
        }),
    );
}

/// The CHANGELOG of a release, on GitHub.
pub fn changelog_url(v: Version) -> String {
    format!("https://github.com/giong-run/Giong/blob/v{v}/CHANGELOG.md")
}

/// Tokio without runtime features (its traits and `sync`, as giong-compat
/// uses) runs anywhere; every other crate in the list needs the runtime.
pub fn needs_tokio_runtime(name: &str, features: &[String]) -> bool {
    if name != "tokio" {
        return true;
    }
    const RUNTIME: &[&str] = &[
        "full",
        "rt",
        "rt-multi-thread",
        "macros",
        "net",
        "time",
        "fs",
        "process",
        "signal",
        "io-std",
    ];
    features.iter().any(|f| RUNTIME.contains(&f.as_str()))
}

/// The dev profile's `debug` setting, with an edit to `line-tables-only` when
/// it writes full debug information.
pub fn dev_profile_finding(manifest: &str) -> Option<Finding> {
    let finding = || {
        Finding::new(
            Code::SLOW_DEBUG_INFO,
            Severity::Info,
            "debug builds write full debug information",
        )
        .detail("line tables are enough for backtraces, and make rebuilds faster and target/ smaller (measured: 181 to 140 MB for a small giong-web service)")
        .fix("set debug = \"line-tables-only\" under [profile.dev] in Cargo.toml")
    };
    let newline = if manifest.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut offset = 0;
    let mut header_end = None;
    let mut table = String::new();
    let mut line_no = 0u32;
    for line in manifest.split_inclusive('\n') {
        line_no += 1;
        let t = strip_comment(line).trim();
        if let Some(name) = table_header(t) {
            table = name;
            if table == "profile.dev" && header_end.is_none() {
                header_end = Some(offset + line.len());
            }
        } else if let Some((key, value)) = t.split_once('=') {
            let key: String = key.chars().filter(|c| !c.is_whitespace()).collect();
            let value = value.trim();
            // The dev profile written as dotted keys or an inline table:
            // said, but not edited (an edit could duplicate a key).
            let dotted = (table.is_empty() && key.starts_with("profile.dev"))
                || (table == "profile" && (key == "dev" || key.starts_with("dev.")));
            if dotted {
                return manifest_sets_debug(value, &key)
                    .then(|| finding().at("Cargo.toml", line_no, 1));
            }
            if table == "profile.dev" && key == "debug" {
                if !matches!(value, "true" | "2" | "\"full\"" | "'full'") {
                    return None;
                }
                let start = offset + line.find(value).unwrap_or(0);
                return Some(finding().at("Cargo.toml", line_no, 1).edits(vec![Edit {
                    file: "Cargo.toml".into(),
                    start,
                    end: start + value.len(),
                    replacement: "\"line-tables-only\"".into(),
                }]));
            }
        }
        offset += line.len();
    }
    let (start, replacement) = match header_end {
        Some(at) => {
            // A header on the last line, without a line break after it.
            let sep = if manifest[..at].ends_with('\n') {
                ""
            } else {
                newline
            };
            (at, format!("{sep}debug = \"line-tables-only\"{newline}"))
        }
        None => {
            let sep = if manifest.is_empty() || manifest.ends_with(&format!("{newline}{newline}")) {
                String::new()
            } else if manifest.ends_with('\n') {
                newline.to_string()
            } else {
                format!("{newline}{newline}")
            };
            (
                manifest.len(),
                format!("{sep}[profile.dev]{newline}debug = \"line-tables-only\"{newline}"),
            )
        }
    };
    Some(finding().edits(vec![Edit {
        file: "Cargo.toml".into(),
        start,
        end: start,
        replacement,
    }]))
}

/// For the dotted forms: whether the dev profile does not turn full debug
/// information off (`dev.debug = 1`, `dev = { debug = "line-tables-only" }`).
fn manifest_sets_debug(value: &str, key: &str) -> bool {
    if key.ends_with("debug") {
        return matches!(value, "true" | "2" | "\"full\"" | "'full'");
    }
    if key == "dev" || key == "profile.dev" {
        return !value.contains("debug");
    }
    // Another dotted key (`dev.opt-level`): the default debug applies,
    // unless a debug key follows, which this simple reader does not track.
    true
}

/// `[ profile.dev ]` -> `profile.dev`; `None` for a line that is no header.
fn table_header(line: &str) -> Option<String> {
    let inner = line.strip_prefix('[')?.strip_suffix(']')?;
    let inner = inner.trim_start_matches('[').trim_end_matches(']');
    Some(
        inner
            .split('.')
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("."),
    )
}

/// The line without a `#` comment (a `#` inside a string stays).
fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    for (i, c) in line.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '#') => return &line[..i],
            _ => {}
        }
    }
    line
}

/// Whether the dev profile's debug setting comes from outside Cargo.toml:
/// `CARGO_PROFILE_DEV_DEBUG`, or `.cargo/config.toml` in the project or above.
fn debug_set_elsewhere(root: &Path) -> bool {
    if std::env::var_os("CARGO_PROFILE_DEV_DEBUG").is_some() {
        return true;
    }
    root.ancestors().any(|d| {
        ["config.toml", "config"].iter().any(|name| {
            let Ok(text) = std::fs::read_to_string(d.join(".cargo").join(name)) else {
                return false;
            };
            let mut table = String::new();
            text.lines().any(|line| {
                let t = strip_comment(line).trim();
                if let Some(name) = table_header(t) {
                    table = name;
                    return false;
                }
                let key: String = t
                    .split('=')
                    .next()
                    .unwrap_or("")
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                t.contains('=')
                    && ((table == "profile.dev" && key == "debug")
                        || (table == "profile" && key == "dev.debug")
                        || (table.is_empty() && key == "profile.dev.debug"))
            })
        })
    })
}

/// The files called `name` in `settings` ([`dotenv::folders`], the first is
/// the project's root), each with its path from the root. Never read through
/// a link: a cloned repository can commit `.env.example ->
/// ~/.aws/credentials`, and the keys of what it names would reach the
/// report. One that is a link is left out, which the report says.
fn env_files(
    settings: &[PathBuf],
    name: &str,
    r: &mut Report,
) -> Vec<(String, Vec<dotenv::Var>, Vec<dotenv::BadLine>)> {
    let mut files = Vec::new();
    for folder in settings {
        let path = folder.join(name);
        let shown = crate::report::portable(crate::watch::relative(&settings[0], &path));
        match crate::state::read_to_string(&path) {
            Ok(text) => {
                let (vars, bad) = dotenv::parse(&text);
                files.push((shown, vars, bad));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => r.push(
                Finding::new(
                    Code::ENV_MISSING,
                    Severity::Warning,
                    format!("{shown} is not read"),
                )
                .detail(e.to_string())
                .fix(format!("make {shown} a plain file in the project")),
            ),
        }
    }
    files
}

fn env_checks(settings: &[PathBuf], r: &mut Report) {
    let root = &settings[0];
    let examples = env_files(settings, ".env.example", r);
    if examples.is_empty() {
        return;
    }
    let locals = env_files(settings, ".env", r);
    for (shown, _, bad) in &locals {
        for b in bad {
            r.push(
                Finding::new(
                    Code::ENV_MISSING,
                    Severity::Warning,
                    format!("{shown} line {} is not read: {}", b.line, b.why),
                )
                .fix("write it as KEY=value (values with spaces or # in double quotes)")
                .at(shown, b.line, 1),
            );
        }
    }
    let local = dotenv::merge(locals.into_iter().map(|(_, vars, _)| vars));
    let mut values = std::collections::HashMap::new();
    for v in &local {
        values.insert(v.key.clone(), v.value.clone());
    }
    let example = dotenv::merge(examples.iter().map(|(_, vars, _)| vars.clone()));
    // A project fresh from giong new has no .env at all: one command writes it.
    let no_env = !settings
        .iter()
        .any(|folder| crate::state::exists(&folder.join(".env")));
    for v in &example {
        let set = values.contains_key(&v.key) || std::env::var_os(&v.key).is_some();
        if !set {
            let file = examples.iter().rev().find(|(_, vars, _)| vars.contains(v));
            let shown = file.map_or(".env.example", |(shown, ..)| shown);
            r.push(
                Finding::new(
                    Code::ENV_MISSING,
                    Severity::Warning,
                    format!("{} is in {shown} but not set", v.key),
                )
                .detail("neither .env nor the environment sets it")
                .fix(if no_env {
                    format!(
                        "giong env init writes .env from {shown}; then check the value of {} in it",
                        v.key
                    )
                } else {
                    format!(
                        "copy the line for {} from {shown} into .env and fill it in",
                        v.key
                    )
                })
                .at(shown, v.line, 1),
            );
        }
    }
    // The environment goes before `.env`, as for giong dev.
    let given = std::env::var("LISTEN").ok().filter(|v| !v.is_empty());
    let named_in = if given.is_some() {
        "LISTEN in the environment"
    } else {
        ".env"
    };
    let listen = given
        .or_else(|| {
            let mut keys = ["LISTEN", "ADDR", "BIND"].iter();
            keys.find_map(|k| values.get(*k).cloned())
        })
        .or_else(|| values.get("PORT").map(|p| format!("0.0.0.0:{p}")));
    // Where giong dev takes the next free port for that of LISTEN, one in use
    // is nothing to put right.
    let goes_on = values.contains_key("LISTEN") && super::dev::may_take_another_port(root);
    if let Some(addr) = listen.filter(|_| !goes_on) {
        if let Ok(sock) = addr.parse::<std::net::SocketAddr>() {
            if let Err(e) = TcpListener::bind(sock) {
                if e.kind() == std::io::ErrorKind::AddrInUse && !own_dev_serves(root, sock.port()) {
                    // Who holds it, as giong dev says it, when the system tells.
                    let fix = super::devctl::port_owner_fix(sock.port()).unwrap_or_else(|| {
                        if cfg!(target_os = "macos") {
                            format!("lsof -i :{} shows which process; stop it or change the port in .env", sock.port())
                        } else if cfg!(windows) {
                            format!("netstat -ano | findstr :{} shows which process; stop it or change the port in .env", sock.port())
                        } else {
                            format!("ss -ltnp 'sport = :{}' shows which process; stop it or change the port in .env", sock.port())
                        }
                    });
                    r.push(
                        Finding::new(
                            Code::PORT_IN_USE,
                            Severity::Warning,
                            format!("{addr} is already in use"),
                        )
                        .detail(format!(
                            "the service is configured to listen there ({named_in}), and another \
                             process does"
                        ))
                        .fix(fix),
                    );
                }
            }
        }
    }
}

/// Whether this project's own `giong dev` runs and listens on `port`: the
/// service's port is then taken by the service, as it should be.
fn own_dev_serves(root: &Path, port: u16) -> bool {
    let Some(state) = super::devctl::state_here(root) else {
        return false;
    };
    super::dev::runs_here(root, &state) && dev_listens_on(&state, port)
}

/// Whether the `dev.json` of a `giong dev` names an address on `port`.
fn dev_listens_on(state: &giong_json::Value, port: u16) -> bool {
    ["listen", "addresses"]
        .iter()
        .flat_map(|k| state[*k].as_array().into_iter().flatten())
        .filter_map(|a| a.as_str()?.parse::<std::net::SocketAddr>().ok())
        .any(|a| a.port() == port)
}

/// The line and column where `word` first appears as a key (`word =` or `word.`).
fn find_line(text: &str, key: &str) -> (u32, u32) {
    // Only in a table of normal dependencies: [dependencies],
    // [target.'cfg(..)'.dependencies], or the key's own [dependencies.<key>].
    let mut in_deps = false;
    for (i, line) in text.lines().enumerate() {
        let t = strip_comment(line).trim();
        if let Some(table) = table_header(t) {
            if table == format!("dependencies.{key}")
                || table.ends_with(&format!(".dependencies.{key}"))
            {
                return (i as u32 + 1, 1);
            }
            in_deps = table == "dependencies"
                || (table.starts_with("target.") && table.ends_with(".dependencies"));
            continue;
        }
        if !in_deps {
            continue;
        }
        let lead = line.len() - line.trim_start().len();
        let t = line.trim_start();
        let quoted = format!("\"{key}\"");
        if let Some(rest) = t
            .strip_prefix(quoted.as_str())
            .or_else(|| t.strip_prefix(key))
        {
            let rest = rest.trim_start();
            if rest.starts_with('=') || rest.starts_with('.') {
                return (i as u32 + 1, lead as u32 + 1);
            }
        }
    }
    (1, 1)
}

/// Bytes in files under `dir` (not following symbolic links; a file with
/// several hard links, as cargo makes for the binaries it copies up, counts once).
pub fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let Ok(meta) = e.path().symlink_metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(e.path());
            } else if meta.is_file() && first_link(&meta, &mut seen) {
                total += meta.len();
            }
        }
    }
    total
}

#[cfg(unix)]
fn first_link(meta: &std::fs::Metadata, seen: &mut std::collections::HashSet<(u64, u64)>) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.nlink() < 2 || seen.insert((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn first_link(_: &std::fs::Metadata, _: &mut std::collections::HashSet<(u64, u64)>) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(text: &str, f: &Finding) -> String {
        let mut s = text.to_string();
        for e in f.edits.iter().rev() {
            s.replace_range(e.start..e.end, &e.replacement);
        }
        s
    }

    /// A project without any `.env` gets the one command that writes it, and
    /// one with a `.env` the line to add.
    #[test]
    fn a_missing_env_file_is_one_command_to_write() {
        let dir = std::env::temp_dir().join(format!("giong-doctor-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env.example"), "GIONG_TEST_UNSET_A=1\n").unwrap();
        let fix = || {
            let mut r = Report::new("doctor");
            env_checks(std::slice::from_ref(&dir), &mut r);
            assert_eq!(r.findings().len(), 1, "{:?}", r.findings());
            r.findings()[0].fix.clone()
        };
        assert!(fix().starts_with("giong env init "), "{}", fix());
        std::fs::write(dir.join(".env"), "OTHER=1\n").unwrap();
        assert!(fix().starts_with("copy the line "), "{}", fix());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The text says what was checked, so "nothing wrong" reads differently
    /// from "nothing looked at"; the usage line names every flag.
    #[test]
    fn the_text_names_what_was_checked() {
        let mut r = Report::new("doctor");
        r.data("os", json!("linux"));
        r.data("arch", json!("x86_64"));
        r.data("cpus", json!(4));
        r.data("rustc", json!("1.100.1"));
        r.data("kernel", json!("6.18.5"));
        r.data("driver", json!("io_uring"));
        r.data("open_files_limit", json!({"soft": 1024, "hard": 20000}));
        r.data("project", json!("/home/u/api"));
        r.data(
            "giong",
            json!({"locked": {"giong": "1.6.17", "giong-web": "1.6.17"}, "cli": "1.6.17",
                   "latest": "1.6.17"}),
        );
        assert_eq!(
            checked(&r),
            "Checked: Rust 1.100.1, linux 6.18.5 x86_64 (io_uring driver), 4 CPUs, open files \
             20000 (hard limit); project /home/u/api on giong 1.6.17 (newest 1.6.17)."
        );
        r.data("build_sandbox", json!({"works": true, "why": null}));
        assert!(
            checked(&r).contains("(hard limit), the build sandbox works; project"),
            "{}",
            checked(&r)
        );
        r.data(
            "build_sandbox",
            json!({"works": false, "why": "the kernel has no Landlock"}),
        );
        assert!(
            checked(&r).contains("limit), no build sandbox (the kernel has no Landlock); project"),
            "{}",
            checked(&r)
        );
        let mut r = Report::new("doctor");
        r.data("os", json!("macos"));
        r.data("arch", json!("aarch64"));
        r.data("cpus", json!(8));
        r.data("driver", json!("kqueue"));
        r.data(
            "build_sandbox",
            json!({"works": false, "why": "Linux only"}),
        );
        r.data("project", json!(null));
        assert_eq!(
            checked(&r),
            "Checked: macos aarch64 (kqueue driver), 8 CPUs."
        );
        let usage = COMMAND.usage.lines().next().unwrap();
        for f in COMMAND.flags {
            assert!(usage.contains(&format!("--{}", f.name)), "{usage}");
        }
    }

    /// Another process on the service's port is a problem, and the fix names
    /// that process; the project's own `giong dev` serving there is not.
    #[test]
    fn the_projects_own_giong_dev_does_not_take_its_port() {
        let dir =
            std::env::temp_dir().join(format!("giong-doctor-test-{}-port", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".giong")).unwrap();
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = held.local_addr().unwrap().port();
        std::fs::write(dir.join(".env.example"), "LISTEN=127.0.0.1:8080\n").unwrap();
        std::fs::write(dir.join(".env"), format!("LISTEN=127.0.0.1:{port}\n")).unwrap();
        let in_use = |r: &Report| {
            r.findings()
                .iter()
                .find(|f| f.code == Code::PORT_IN_USE)
                .cloned()
        };
        // Another process (this test) holds it.
        let mut r = Report::new("doctor");
        env_checks(std::slice::from_ref(&dir), &mut r);
        let f = in_use(&r).expect("the port is taken");
        if cfg!(target_os = "linux") {
            let me = std::process::id();
            assert!(f.fix.contains(&format!("pid {me}")), "{}", f.fix);
        }
        // A dev.json left by a giong dev that no longer runs (this process
        // is not one) changes nothing.
        let pid = u64::from(std::process::id());
        let state = json!({"pid": pid, "pid_started": super::super::dev::started(pid),
                           "listen": [format!("127.0.0.1:{port}")]});
        std::fs::write(dir.join(".giong/dev.json"), state.to_string()).unwrap();
        let mut r = Report::new("doctor");
        env_checks(std::slice::from_ref(&dir), &mut r);
        assert!(in_use(&r).is_some(), "{:?}", r.findings());
        // What a running one names: its own port is not taken by another.
        assert!(dev_listens_on(&state, port));
        assert!(dev_listens_on(
            &json!({"addresses": [format!("[::1]:{port}")]}),
            port
        ));
        assert!(!dev_listens_on(&json!({"listen": ["127.0.0.1:1"]}), port));
        assert!(!dev_listens_on(&json!({}), port));
        // In a git worktree the main checkout has it as a rule, and giong dev
        // takes the next one.
        std::fs::write(dir.join(".git"), "gitdir: /w/.git/worktrees/a\n").unwrap();
        let mut r = Report::new("doctor");
        env_checks(std::slice::from_ref(&dir), &mut r);
        assert_eq!(in_use(&r), None);
        // Not for a port that only the service reads.
        std::fs::write(dir.join(".env"), format!("BIND=127.0.0.1:{port}\n")).unwrap();
        let mut r = Report::new("doctor");
        env_checks(std::slice::from_ref(&dir), &mut r);
        assert!(in_use(&r).is_some(), "{:?}", r.findings());
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dev_profile_is_fixed_in_every_shape() {
        // No profile at all: one is appended.
        let m = "[package]\nname = \"a\"\n";
        let f = dev_profile_finding(m).unwrap();
        assert!(f.fixable);
        assert_eq!(
            apply(m, &f),
            "[package]\nname = \"a\"\n\n[profile.dev]\ndebug = \"line-tables-only\"\n"
        );
        // A profile without `debug`: the key is added under the header.
        let m = "[profile.dev]\nopt-level = 1\n\n[dependencies]\n";
        let f = dev_profile_finding(m).unwrap();
        assert_eq!(
            apply(m, &f),
            "[profile.dev]\ndebug = \"line-tables-only\"\nopt-level = 1\n\n[dependencies]\n"
        );
        // Full debug info written out: the value is replaced.
        for v in ["true", "2", "\"full\""] {
            let m = format!("[profile.dev]\ndebug = {v} # why\n");
            let f = dev_profile_finding(&m).unwrap();
            assert_eq!(
                apply(&m, &f),
                "[profile.dev]\ndebug = \"line-tables-only\" # why\n"
            );
            assert_eq!(f.place.as_ref().unwrap().line, 2);
        }
        // Already light: nothing to say.
        for v in ["\"line-tables-only\"", "0", "false", "1", "\"limited\""] {
            assert!(dev_profile_finding(&format!("[profile.dev]\ndebug = {v}\n")).is_none());
        }
        // Every header spelling, a comment, CRLF, no final line break.
        for (m, want) in [
            (
                "[profile.dev] # fast\nopt-level = 1\n",
                "[profile.dev] # fast\ndebug = \"line-tables-only\"\nopt-level = 1\n",
            ),
            (
                "[ profile.dev ]\n",
                "[ profile.dev ]\ndebug = \"line-tables-only\"\n",
            ),
            (
                "[profile.dev]",
                "[profile.dev]\ndebug = \"line-tables-only\"\n",
            ),
            (
                "[package]\r\n",
                "[package]\r\n\r\n[profile.dev]\r\ndebug = \"line-tables-only\"\r\n",
            ),
            (
                "[profile.dev]\ndebug = 'full'\n",
                "[profile.dev]\ndebug = \"line-tables-only\"\n",
            ),
        ] {
            assert_eq!(apply(m, &dev_profile_finding(m).unwrap()), want, "{m:?}");
        }
        // Dotted forms: said, never edited.
        for m in [
            "[profile]\ndev = { opt-level = 1 }\n",
            "[profile]\ndev.opt-level = 1\n",
            "profile.dev.debug = true\n",
        ] {
            let f = dev_profile_finding(m).unwrap();
            assert!(!f.fixable, "{m:?}");
        }
        assert!(dev_profile_finding("[profile]\ndev = { debug = 1 }\n").is_none());
        // `debug` of another profile does not count.
        let m = "[profile.release]\ndebug = true\n";
        assert!(dev_profile_finding(m).is_some());
        assert!(apply(m, &dev_profile_finding(m).unwrap())
            .ends_with("[profile.dev]\ndebug = \"line-tables-only\"\n"));
    }

    #[test]
    fn tokio_only_counts_with_its_runtime() {
        let f = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(!needs_tokio_runtime("tokio", &f(&[])));
        assert!(!needs_tokio_runtime("tokio", &f(&["io-util", "sync"])));
        assert!(needs_tokio_runtime("tokio", &f(&["full"])));
        assert!(needs_tokio_runtime("tokio", &f(&["sync", "rt"])));
        assert!(needs_tokio_runtime("sqlx", &f(&[])));
    }

    #[test]
    fn which_kernels_count_rings() {
        assert!(!counts_rings_as_locked(Version(6, 13, 9)));
        assert!(counts_rings_as_locked(Version(6, 14, 0)));
        assert!(counts_rings_as_locked(Version(6, 18, 44)));
        assert!(!counts_rings_as_locked(Version(6, 18, 58)));
        assert!(counts_rings_as_locked(Version(7, 2, 5)));
        assert!(!counts_rings_as_locked(Version(7, 3, 0)));
    }

    #[test]
    fn manifest_lines() {
        let m = "[dependencies]\nserde = \"1\"\n  sqlx = { version = \"0.8\" }\ntokio.workspace = true\n";
        assert_eq!(find_line(m, "sqlx"), (3, 3));
        assert_eq!(find_line(m, "tokio"), (4, 1));
        assert_eq!(find_line(m, "axum"), (1, 1));
        // Not in [workspace.dependencies] or dev-dependencies; a renamed one
        // by its key; a [dependencies.<key>] table.
        let m = "[workspace.dependencies]\ntokio = \"1\"\n[dev-dependencies]\nrt = \"1\"\n[dependencies]\nrt = { package = \"tokio\" }\n[dependencies.sqlx]\nversion = \"0.8\"\n";
        assert_eq!(find_line(m, "rt"), (6, 1));
        assert_eq!(find_line(m, "tokio"), (1, 1));
        assert_eq!(find_line(m, "sqlx"), (7, 1));
    }

    /// In a workspace member the root's `.env` and the member's own count
    /// together, and a finding names the file it is about.
    #[test]
    fn a_members_settings_are_the_workspaces_and_its_own() {
        let d = std::env::temp_dir().join(format!("giong-doctor-member-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let member = d.join("crates/api");
        std::fs::create_dir_all(&member).unwrap();
        let example = "KEY_FROM_ROOT=\nKEY_FROM_MEMBER=\nKEY_FROM_NOWHERE=\n";
        std::fs::write(member.join(".env.example"), example).unwrap();
        std::fs::write(d.join(".env"), "KEY_FROM_ROOT=1\nno sign\n").unwrap();
        std::fs::write(member.join(".env"), "KEY_FROM_MEMBER=1\n").unwrap();
        let mut r = Report::new("doctor");
        env_checks(&dotenv::folders(&d, &member), &mut r);
        let found: Vec<(&str, &str)> = r
            .findings()
            .iter()
            .map(|f| (f.title.as_str(), f.place.as_ref().unwrap().file.as_str()))
            .collect();
        let missing = "KEY_FROM_NOWHERE is in crates/api/.env.example but not set";
        assert_eq!(
            found,
            [
                (".env line 2 is not read: no = in the line", ".env"),
                (missing, "crates/api/.env.example"),
            ]
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A linked `.env.example` or `.env` is not read (it could name a file
    /// outside the project), and the report says so.
    #[cfg(unix)]
    #[test]
    fn env_files_are_never_read_through_a_link() {
        let d = std::env::temp_dir().join(format!("giong-cli-doctor-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("p")).unwrap();
        std::fs::write(d.join("secret"), "aws_secret_access_key=abc\n").unwrap();
        std::os::unix::fs::symlink(d.join("secret"), d.join("p/.env.example")).unwrap();
        let mut r = Report::new("doctor");
        env_checks(&[d.join("p")], &mut r);
        let titles: Vec<&str> = r.findings().iter().map(|f| f.title.as_str()).collect();
        assert_eq!(titles, [".env.example is not read"]);

        // A plain .env.example, a linked .env: its keys count as unset.
        std::fs::remove_file(d.join("p/.env.example")).unwrap();
        std::fs::write(d.join("p/.env.example"), "KEY_ONLY_IN_EXAMPLE=\n").unwrap();
        std::fs::write(d.join("secret"), "KEY_ONLY_IN_EXAMPLE=1\n").unwrap();
        std::os::unix::fs::symlink(d.join("secret"), d.join("p/.env")).unwrap();
        let mut r = Report::new("doctor");
        env_checks(&[d.join("p")], &mut r);
        let titles: Vec<&str> = r.findings().iter().map(|f| f.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                ".env is not read",
                "KEY_ONLY_IN_EXAMPLE is in .env.example but not set"
            ]
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn dir_size_counts_files() {
        let d = std::env::temp_dir().join(format!("giong-cli-size-{}", std::process::id()));
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::write(d.join("x"), [0u8; 10]).unwrap();
        std::fs::write(d.join("a/b/y"), [0u8; 5]).unwrap();
        assert_eq!(dir_size(&d), 15);
        #[cfg(unix)]
        {
            std::fs::hard_link(d.join("x"), d.join("a/x2")).unwrap();
            assert_eq!(dir_size(&d), 15, "a hard link counts once");
        }
        std::fs::remove_dir_all(&d).unwrap();
        assert_eq!(dir_size(&d), 0);
    }
}
