//! `giong dev` in the layouts a project can have besides one package in one
//! directory: path dependencies outside of it, a workspace with several
//! services, an address that moves, an environment with `CI`. In each, what
//! `giong dev wait` says must be true about the code that answers.
//!
//! As in `dev_ctl`, the services are std-only and every test has its own
//! `GIONG_HOME`. No test sleeps for a build: after a save `giong dev wait`
//! returns once the files as they are serve, or have failed.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use giong_json::Value;

use crate::harness::*;

/// Answers every request with `answer()`, which each test adds, on the
/// socket `giong dev` hands down or else on `LISTEN`.
const SERVICE: &str = r#"use std::io::{Read, Write};
use std::net::TcpListener;

#[cfg(unix)]
fn handed() -> Option<TcpListener> {
    use std::os::fd::FromRawFd;
    let sockets = std::env::var("GIONG_DEV_LISTEN").ok()?;
    let fd = sockets.split('=').next()?.parse().ok()?;
    let ready = std::env::var("GIONG_DEV_READY").ok()?.parse().ok()?;
    let listener = unsafe { TcpListener::from_raw_fd(fd) };
    listener.set_nonblocking(false).unwrap();
    let mut ready = unsafe { std::fs::File::from_raw_fd(ready) };
    ready.write_all(b"\n").unwrap();
    Some(listener)
}

#[cfg(not(unix))]
fn handed() -> Option<TcpListener> {
    None
}

fn main() {
    let at = std::env::var("LISTEN").expect("LISTEN");
    let listener = handed().unwrap_or_else(|| TcpListener::bind(&at).unwrap());
    println!("listening on {at}");
    for s in listener.incoming() {
        let Ok(mut s) = s else { continue };
        let mut buf = [0u8; 1024];
        let _ = s.read(&mut buf);
        let body: String = answer();
        let head = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: ";
        let _ = write!(s, "{head}{}\r\n\r\n{body}", body.len());
    }
}
"#;

fn service(answer: &str) -> String {
    format!("{SERVICE}\nfn answer() -> String {{\n    {answer}\n}}\n")
}

/// The Cargo.toml of a package that is no workspace's member.
fn alone(name: &str, rest: &str) -> String {
    format!("{}\n[workspace]\n", member(name, rest))
}

fn member(name: &str, rest: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}\n")
}

/// A `giong dev` run in `at`, a directory of `dir`, stopped at the end of the
/// test whatever happened.
struct Dev<'a> {
    dir: &'a TempDir,
    at: &'static str,
}

impl Dev<'_> {
    fn giong(&self, at: &str, words: &[&str]) -> Run {
        // What the environment of the test run may set, and these tests are
        // about.
        ["LISTEN", "WORKERS", "CI", "CARGO_INCREMENTAL", "SETTING"]
            .into_iter()
            .fold(giong(words.iter().copied()).arg("--json"), Run::env_remove)
            .dir(self.dir.join(at))
            .env("GIONG_HOME", self.dir.join("home"))
            .timeout(Duration::from_secs(300))
    }

    fn start(&self) {
        let out = self.giong(self.at, &["dev", "--background"]).run();
        out.expect_code(0);
    }

    /// `giong dev wait`: its report, and its exit code checked.
    fn wait(&self, code: i32) -> Value {
        let out = self.giong(self.at, &["dev", "wait"]).run();
        let v = out.report("dev");
        assert_eq!(out.code(), code, "{}\n{}", out.dump(), self.log());
        v
    }

    fn log(&self) -> String {
        let root = self.root();
        std::fs::read_to_string(root.join(".giong/runner.log")).unwrap_or_default()
    }

    /// The directory that has `.giong`: the workspace's root.
    fn root(&self) -> PathBuf {
        let at = self.dir.join(self.at);
        let root = at.ancestors().find(|d| d.join(".giong").is_dir());
        root.unwrap_or(&at).to_path_buf()
    }

    /// What the background runner told, oldest first.
    fn events(&self, event: &str) -> Vec<Value> {
        self.log()
            .lines()
            .filter_map(|l| giong_json::parse(l).ok())
            .filter(|v| v["event"] == event)
            .collect()
    }

    /// Checks what the first request that gets an answer gets. One that
    /// came to the old build as it stopped has none, and is sent again.
    fn answers(&self, port: u16, want: &str) {
        let start = Instant::now();
        let got = loop {
            if let Some(body) = body_of(port) {
                break body;
            }
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "nothing answers on {port}:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(got, want, "{}", self.log());
    }
}

impl Drop for Dev<'_> {
    fn drop(&mut self) {
        let stop = self.giong(self.at, &["dev", "stop"]);
        let _ = stop.timeout(Duration::from_secs(90)).run();
    }
}

/// The body of the answer on `port`, when a whole one comes.
fn body_of(port: u16) -> Option<String> {
    let mut s =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(500))
            .ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    out.split_once("\r\n\r\n").map(|(_, b)| b.to_string())
}

fn listen(port: u16) -> String {
    format!("LISTEN=127.0.0.1:{port}\n")
}

/// A package next to the project that the service is built from: a save in
/// it serves like one in the project. The first save comes right after the
/// first build, before anything outside the project was watched.
#[test]
fn a_path_dependency_outside_the_project_is_watched() {
    if !toolchain("a_path_dependency_outside_the_project_is_watched") {
        return;
    }
    let dir = TempDir::new("layout-path");
    let port = free_port();
    let word = |w: &str| format!("pub fn word() -> &'static str {{\n    \"{w}\"\n}}\n");
    dir.write("app/.env", &listen(port));
    dir.write(
        "app/Cargo.toml",
        &alone("app", "[dependencies]\nshared = { path = \"../shared\" }\n"),
    );
    dir.write("app/src/main.rs", &service("shared::word().into()"));
    dir.write("shared/Cargo.toml", &member("shared", ""));
    dir.write("shared/src/lib.rs", &word("one"));
    let dev = Dev {
        dir: &dir,
        at: "app",
    };
    dev.start();
    dir.write("shared/src/lib.rs", &word("two"));
    dev.wait(0);
    dev.answers(port, "two");
    let changed = dev.events("changed");
    let told = changed[0]["message"].as_str().unwrap_or("");
    // With the separator of the system.
    let file: PathBuf = ["..", "shared", "src", "lib.rs"].iter().collect();
    assert_eq!(told, format!("{} changed", file.display()));

    // What no service reads, there as here: the build that serves is kept.
    let restarts = dev.wait(0)["data"]["restarts"].clone();
    dir.write("shared/README.md", "# shared\n");
    dir.write("shared/tests/more.rs", "#[test]\nfn more() {}\n");
    assert_eq!(dev.wait(0)["data"]["restarts"], restarts, "{}", dev.log());
    let ready = dev.events("ready");
    assert_eq!(ready.last().unwrap()["kept"], true, "{}", dev.log());

    // Its manifest does not parse, and is mended: cargo names no package of
    // the build that failed.
    dir.write("shared/Cargo.toml", "oops\n");
    let v = dev.wait(1);
    assert_eq!(v["findings"][0]["code"], "GIONG-E5009", "{v:#}");
    dir.write("shared/Cargo.toml", &member("shared", ""));
    dev.wait(0);
    dev.answers(port, "two");

    // A dependency that is added while it runs is watched from then on.
    dir.write("late/Cargo.toml", &member("late", ""));
    dir.write("late/src/lib.rs", &word("three"));
    dir.write(
        "app/Cargo.toml",
        &alone("app", "[dependencies]\nlate = { path = \"../late\" }\n"),
    );
    dir.write("app/src/main.rs", &service("late::word().into()"));
    dev.wait(0);
    dev.answers(port, "three");
    dir.write("late/src/lib.rs", &word("four"));
    dev.wait(0);
    dev.answers(port, "four");
}

/// `[patch]` with a path is a package read from disk too.
#[test]
fn a_patched_package_is_watched() {
    if !toolchain("a_patched_package_is_watched") {
        return;
    }
    let dir = TempDir::new("layout-patch");
    let port = free_port();
    let word = |w: &str| format!("pub fn word() -> &'static str {{\n    \"{w}\"\n}}\n");
    dir.write("app/.env", &listen(port));
    dir.write("app/.cargo/config.toml", "[net]\noffline = true\n");
    dir.write(
        "app/Cargo.toml",
        &alone(
            "app",
            "[dependencies]\ngiong-e2e-patched = \"0.1\"\n\
             [patch.crates-io]\ngiong-e2e-patched = { path = \"../fork\" }\n",
        ),
    );
    dir.write(
        "app/src/main.rs",
        &service("giong_e2e_patched::word().into()"),
    );
    dir.write("fork/Cargo.toml", &member("giong-e2e-patched", ""));
    dir.write("fork/src/lib.rs", &word("one"));
    let dev = Dev {
        dir: &dir,
        at: "app",
    };
    dev.start();
    dev.answers(port, "one");
    dir.write("fork/src/lib.rs", &word("two"));
    dev.wait(0);
    dev.answers(port, "two");
}

/// A dependency reads its version from the Cargo.toml of a workspace of its
/// own, which is in no package's directory: it is watched from the build that
/// first reads it, and still when a save broke it or it was gone for a while.
#[test]
fn a_dependencys_workspace_is_watched() {
    if !toolchain("a_dependencys_workspace_is_watched") {
        return;
    }
    let dir = TempDir::new("layout-group");
    let port = free_port();
    dir.write("app/.env", &listen(port));
    // Only the tests need testkit: no build of the service reads it.
    dir.write(
        "app/Cargo.toml",
        &alone(
            "app",
            "[dependencies]\none = { path = \"../group/one\" }\n\
             [dev-dependencies]\ntestkit = { path = \"../testkit\" }\n",
        ),
    );
    dir.write("app/src/main.rs", &service("one::VERSION.into()"));
    dir.write("testkit/Cargo.toml", &member("testkit", ""));
    dir.write("testkit/src/lib.rs", "");
    dir.write("group/one/Cargo.toml", &member("one", ""));
    dir.write(
        "group/one/src/lib.rs",
        "pub const VERSION: &str = env!(\"CARGO_PKG_VERSION\");\n",
    );
    let group = |version: &str| {
        dir.write(
            "group/Cargo.toml",
            &format!(
                "[workspace]\nmembers = [\"one\"]\n[workspace.package]\nversion = \"{version}\"\n"
            ),
        )
    };
    let dev = Dev {
        dir: &dir,
        at: "app",
    };
    dev.start();
    dev.answers(port, "0.1.0");

    group("0.2.0");
    let inherits = member("one", "").replace("version = \"0.1.0\"", "version.workspace = true");
    dir.write("group/one/Cargo.toml", &inherits);
    dev.wait(0);
    dev.answers(port, "0.2.0");
    dir.write("group/Cargo.toml", "oops\n");
    dev.wait(1);
    let manifest = group("0.3.0");
    dev.wait(0);
    dev.answers(port, "0.3.0");
    std::fs::remove_file(manifest).unwrap();
    dev.wait(1);
    group("0.4.0");
    dev.wait(0);
    dev.answers(port, "0.4.0");

    // An error in the code changes nothing about what is watched.
    let watched = || {
        let notes = dev.events("note");
        notes.iter().filter(|n| n["roots"].is_array()).count()
    };
    let before = watched();
    dir.write("app/src/main.rs", &service("one::NOTHING.into()"));
    dev.wait(1);
    assert_eq!(watched(), before, "{}", dev.log());
}

/// A dependency behind a symbolic link is watched where it is, and its tests
/// are no more to the service than those of any other package.
#[cfg(unix)]
#[test]
fn a_dependency_behind_a_link_is_one_like_the_others() {
    if !toolchain("a_dependency_behind_a_link_is_one_like_the_others") {
        return;
    }
    let dir = TempDir::new("layout-link");
    let port = free_port();
    dir.write("app/.env", &listen(port));
    dir.write(
        "app/Cargo.toml",
        &alone("app", "[dependencies]\nshared = { path = \"shared\" }\n"),
    );
    dir.write("app/src/main.rs", &service("shared::WORD.into()"));
    dir.write("the real one/Cargo.toml", &member("shared", ""));
    let word = |w: &str| format!("pub const WORD: &str = \"{w}\";\n");
    dir.write("the real one/src/lib.rs", &word("one"));
    std::os::unix::fs::symlink("../the real one", dir.join("app/shared")).unwrap();
    let dev = Dev {
        dir: &dir,
        at: "app",
    };
    dev.start();
    dir.write("app/shared/src/lib.rs", &word("two"));
    let restarts = dev.wait(0)["data"]["restarts"].clone();
    dev.answers(port, "two");
    dir.write("the real one/tests/cases.json", "{}\n");
    assert_eq!(dev.wait(0)["data"]["restarts"], restarts, "{}", dev.log());
    let ready = dev.events("ready");
    assert_eq!(ready.last().unwrap()["kept"], true, "{}", dev.log());
}

/// A workspace with two services, `api` and `jobs`, started in the first
/// one's directory.
fn workspace(tag: &str) -> TempDir {
    let dir = TempDir::new(tag);
    dir.write(
        "ws/Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/api\", \"crates/jobs\"]\n",
    );
    let setting = "std::env::var(\"SETTING\").unwrap_or_default()";
    for name in ["api", "jobs"] {
        dir.write(&format!("ws/crates/{name}/Cargo.toml"), &member(name, ""));
        dir.write(
            &format!("ws/crates/{name}/src/main.rs"),
            &service(&format!("format!(\"{name} {{}}\", {setting})")),
        );
    }
    dir
}

/// A member's `.env` and `.env.example` count beside the workspace's, and
/// win, for the service, `giong env` and `giong test` alike.
#[test]
fn a_workspace_members_own_settings_win() {
    if !toolchain("a_workspace_members_own_settings_win") {
        return;
    }
    let dir = workspace("layout-env");
    let (roots, members) = (free_port(), free_port());
    dir.write("ws/.env", &format!("{}SETTING=root\n", listen(roots)));
    // The address only in the member's example, below the root's .env.
    dir.write("ws/crates/api/.env.example", "SETTING=\n");
    dir.write("ws/crates/api/.env", &listen(members));
    let dev = Dev {
        dir: &dir,
        at: "ws/crates/api",
    };
    dev.start();
    dev.answers(members, "api root");
    assert_eq!(body_of(roots), None, "the root's LISTEN was used");
    let status = dev.giong(dev.at, &["dev", "status"]).run().report("dev");
    let address = format!("127.0.0.1:{members}");
    assert_eq!(status["data"]["addresses"][0], *address, "{status:#}");
    assert_eq!(status["data"]["bin"], "api", "{status:#}");

    // A save of the member's .env restarts with it.
    dir.write(
        "ws/crates/api/.env",
        &format!("{}SETTING=member\n", listen(members)),
    );
    dev.wait(0);
    dev.answers(members, "api member");

    let get = |at: &str, key: &str| {
        let out = dev.giong(at, &["env", "get", key]).run();
        out.report("env")["data"]["value"].clone()
    };
    assert_eq!(get("ws/crates/api", "SETTING"), "member");
    assert_eq!(get("ws/crates/api", "LISTEN"), *address);
    assert_eq!(get("ws/crates/jobs", "SETTING"), "root");
    assert_eq!(get("ws", "SETTING"), "root");
    let out = dev.giong("ws/crates/api", &["env", "show"]).run();
    let v = out.report("env");
    let file = |key: &str| {
        let rows = v["data"]["keys"].as_array().unwrap();
        let row = rows.iter().find(|r| r["key"] == key);
        row.unwrap()["file"].clone()
    };
    assert_eq!(file("SETTING"), ".env", "{v:#}");

    dir.write(
        "ws/crates/api/tests/settings.rs",
        "#[test]\nfn settings() {\n    \
         assert_eq!(std::env::var(\"SETTING\").as_deref(), Ok(\"member\"));\n}\n",
    );
    let out = dev.giong("ws/crates/api", &["test"]).run();
    assert_eq!(out.code(), 0, "{}", out.dump());
}

/// A relative SQLite path is one file for the service and for `giong db`,
/// whichever `.env` of the workspace names it, and the one that `giong db
/// reset` starts over. For the member's own `.env`, `giong db` meant a file in
/// the member's directory, which it said was not made yet while the service
/// had it open at the root.
#[test]
fn a_relative_sqlite_path_is_one_file_for_the_service_and_giong_db() {
    if !toolchain("a_relative_sqlite_path_is_one_file_for_the_service_and_giong_db") {
        return;
    }
    let dir = TempDir::new("layout-sqlite");
    let port = free_port();
    let at = "ws/crates/api";
    dir.write("ws/Cargo.toml", "[workspace]\nmembers = [\"crates/api\"]\n");
    // In a table that cargo ignores, so the build stays offline.
    let sqlite = "\n[package.metadata.e2e]\nrusqlite = \"1\"\n";
    dir.write("ws/crates/api/Cargo.toml", &member("api", sqlite));
    dir.write(
        "ws/crates/api/src/main.rs",
        &service(
            "let url = std::env::var(\"DATABASE_URL\").unwrap();\n    \
             let file = std::path::Path::new(url.strip_prefix(\"sqlite:\").unwrap());\n    \
             std::fs::create_dir_all(file.parent().unwrap()).unwrap();\n    \
             std::fs::write(file, \"SQLite format 3\\0\").unwrap();\n    \
             std::fs::canonicalize(file).unwrap().display().to_string()",
        ),
    );
    dir.write("ws/.env", "DATABASE_URL=sqlite:data/root.db\n");
    dir.write("ws/crates/api/.env", &listen(port));
    let dev = Dev { dir: &dir, at };
    let db = |words: &[&str]| {
        // Without the sqlite3 shell, whatever this machine has.
        let run = dev.giong(at, words).env("PATH", "");
        let run = run.env("CARGO", env!("CARGO"));
        run.env_remove("DATABASE_URL").run().report("db")
    };
    let real = |p: &str| std::fs::canonicalize(PathBuf::from(p)).unwrap();
    dev.start();
    for name in ["root", "member"] {
        if name == "member" {
            let url = format!("{}DATABASE_URL=sqlite:data/member.db\n", listen(port));
            dir.write("ws/crates/api/.env", &url);
            dev.wait(0);
        }
        let opened = PathBuf::from(body_of(port).unwrap_or_else(|| panic!("{}", dev.log())));
        assert!(opened.ends_with(format!("data/{name}.db")), "{opened:?}");
        let v = db(&["db", "status"]);
        assert_eq!(real(v["data"]["file"].as_str().unwrap()), opened, "{v:#}");
        let v = db(&["db", "reset", "--yes"]);
        assert_eq!(
            real(v["data"]["moved"]["to"].as_str().unwrap()).parent(),
            opened.parent()
        );
        assert!(!opened.exists() || dev.wait(0)["ok"] == true, "{v:#}");
    }
    assert!(!dir.join("ws/crates/api/data").exists());
}

/// A member can lie beside the root of its workspace, which its Cargo.toml
/// then names: nothing above it tells of one. `giong dev` starts its service at
/// that root too, so a relative SQLite path of `giong db` counts from there.
#[test]
fn a_member_beside_its_workspaces_root_has_the_same_sqlite_file() {
    if !toolchain("a_member_beside_its_workspaces_root_has_the_same_sqlite_file") {
        return;
    }
    let dir = TempDir::new("layout-beside");
    dir.write("root/Cargo.toml", "[workspace]\nmembers = [\"../api\"]\n");
    let rest = "workspace = \"../root\"\n\n[package.metadata.e2e]\nrusqlite = \"1\"\n";
    dir.write("api/Cargo.toml", &member("api", rest));
    dir.write("api/src/main.rs", "fn main() {}\n");
    dir.write("api/.env", "DATABASE_URL=sqlite:data/shop.db\n");
    let db = |words: &[&str]| {
        giong(words.iter().copied())
            .arg("--json")
            .dir(dir.join("api"))
            .env("GIONG_HOME", dir.join("home"))
            // Without the sqlite3 shell, which would make the file again.
            .env("PATH", "")
            .env("CARGO", env!("CARGO"))
            .env_remove("DATABASE_URL")
            .run()
    };
    let out = db(&["db", "status"]);
    let v = out.report("db");
    let file = PathBuf::from(v["data"]["file"].as_str().unwrap_or(""));
    assert_eq!(file, dir.join("root/data/shop.db"), "{}", out.dump());

    // The files of the project are those of the root and of the member.
    for (url, file, moved) in [
        ("../root/data/a.db", "root/data/a.db", true),
        ("../api/data/b.db", "api/data/b.db", true),
        ("../other/c.db", "other/c.db", false),
    ] {
        dir.write("api/.env", &format!("DATABASE_URL=sqlite:{url}\n"));
        dir.write(file, "SQLite format 3\0");
        let out = db(&["db", "reset", "--yes"]);
        let v = out.report("db");
        assert_eq!(
            v["data"]["moved"]["to"].is_string(),
            moved,
            "{}",
            out.dump()
        );
        let left = std::fs::read_to_string(dir.join(file)).unwrap_or_default();
        assert_eq!(left.is_empty(), moved, "{}", out.dump());
    }
}

/// The place of a failed migration counts from the root of the workspace, as
/// that of a compiler error does. The service knows its own package only.
#[test]
fn a_failed_migration_of_a_member_has_a_file_that_is_there() {
    if !toolchain("a_failed_migration_of_a_member_has_a_file_that_is_there") {
        return;
    }
    let dir = workspace("layout-migration");
    dir.write("ws/crates/api/migrations/0002_age.sql", "\n\nALTR\n");
    // As the src/migrations.rs of giong new says it.
    dir.write(
        "ws/crates/api/src/main.rs",
        "fn main() {\n    eprintln!(\"api: GIONG-E5044: migrations/0002_age.sql:3 failed: near \
         ALTR\");\n    std::process::exit(1);\n}\n",
    );
    let at = "ws/crates/api";
    let dev = Dev { dir: &dir, at };
    let out = dev.giong(at, &["dev", "--once"]).run();
    out.expect_code(1);
    let report = out.stdout.lines().last().expect("the report is last");
    let v = giong_json::parse(report).expect("a JSON report");
    let f = &v["findings"][0];
    assert_eq!(f["code"], "GIONG-E5044", "{v:#}");
    assert_eq!(f["file"], "crates/api/migrations/0002_age.sql", "{v:#}");
    assert_eq!(f["line"], 3, "{v:#}");
}

/// One `giong dev` serves one binary of a workspace: a second start that asks
/// for another one says so, and what to run. One that asks for the same is
/// met by what runs.
#[test]
fn a_background_start_for_another_binary_is_no_success() {
    if !toolchain("a_background_start_for_another_binary_is_no_success") {
        return;
    }
    let dir = workspace("layout-other");
    let port = free_port();
    dir.write("ws/.env", &listen(port));
    let dev = Dev {
        dir: &dir,
        at: "ws/crates/api",
    };
    dev.start();
    let pid = dev.wait(0)["data"]["service_pid"].clone();
    let again = |at: &str, words: &[&str]| {
        let words: Vec<&str> = ["dev", "--background"]
            .iter()
            .chain(words)
            .copied()
            .collect();
        let out = dev.giong(at, &words).run();
        (out.code(), out.report("dev"))
    };
    let other = free_port().to_string();
    let other = format!("127.0.0.1:{other}");
    for (at, words, says) in [
        (
            "ws/crates/api",
            &["--bin", "jobs"][..],
            "not with the binary jobs",
        ),
        ("ws", &["--bin", "jobs"], "not with the binary jobs"),
        ("ws/crates/jobs", &[], "not with jobs, the package of this"),
        ("ws/crates/api", &["--release"], "a release build"),
        ("ws/crates/api", &["--listen", &other], &other),
        ("ws/crates/api", &["--workers", "7"], "7 workers"),
    ] {
        let (code, v) = again(at, words);
        assert_eq!(code, 1, "{at} {words:?}: {v:#}");
        let f = &v["findings"][0];
        assert_eq!(f["code"], "GIONG-E5022", "{v:#}");
        let title = f["title"].as_str().unwrap();
        let runs = format!("the binary api on http://127.0.0.1:{port}");
        assert!(title.contains(&runs) && title.contains(says), "{title}");
        let command = ["giong dev --background"].iter().chain(words);
        let command: Vec<&str> = command.copied().collect();
        let fix = format!("giong dev stop, then {}", command.join(" "));
        assert!(f["fix"].as_str().unwrap().contains(&fix), "{f:#}");
        // The status of what runs, for a script that reads it.
        assert_eq!(v["data"]["bin"], "api", "{v:#}");
    }
    let same = format!("127.0.0.1:{port}");
    for (at, words) in [
        ("ws/crates/api", &[][..]),
        ("ws/crates/api", &["--bin", "api", "--listen", &same]),
        ("ws/crates/jobs", &["--bin", "api"]),
        // What it gets without being asked.
        ("ws/crates/api", &["--workers", "2"]),
        // Two packages have a binary, and none was named.
        ("ws", &[]),
    ] {
        let (code, v) = again(at, words);
        assert_eq!(code, 0, "{at} {words:?}: {v:#}");
        assert_eq!(v["data"]["service_pid"], pid, "{v:#}");
    }
    dev.answers(port, "api ");
}

/// `LISTEN` changed in `.env`, or in the `.env.example` that supplied it,
/// moves the service: the old port closes, and the ready line, the status and
/// `.giong/dev.json` name the new one. One that is taken is a start that
/// failed, and the next save tries again.
#[test]
fn a_listen_changed_in_dotenv_moves_the_service() {
    if !toolchain("a_listen_changed_in_dotenv_moves_the_service") {
        return;
    }
    // On Unix the sockets are giong dev's for a giong of the service's own
    // (a path dependency named giong), and the service's without one.
    let fake = "[dependencies]\ngiong = { path = \"fakegiong\" }\n";
    for (tag, giong, file) in [
        ("layout-move", "", "app/.env"),
        ("layout-move-handed", fake, "app/.env"),
        ("layout-move-example", fake, "app/.env.example"),
    ] {
        let dir = TempDir::new(tag);
        let (first, second) = (free_port(), free_port());
        dir.write(file, &listen(first));
        dir.write("app/Cargo.toml", &alone("app", giong));
        dir.write("app/src/main.rs", &service("\"one\".into()"));
        dir.write("app/fakegiong/Cargo.toml", &member("giong", ""));
        dir.write("app/fakegiong/src/lib.rs", "");
        let dev = Dev {
            dir: &dir,
            at: "app",
        };
        dev.start();
        dev.answers(first, "one");

        dir.write(file, &listen(second));
        let v = dev.wait(0);
        let address = format!("127.0.0.1:{second}");
        assert_eq!(v["data"]["addresses"][0], *address, "{v:#}");
        dev.answers(second, "one");
        assert_eq!(body_of(first), None, "the old address still answers");
        TcpListener::bind(("127.0.0.1", first)).expect("the old port is free");
        let state = giong_json::parse(&dir.read("app/.giong/dev.json")).unwrap();
        assert_eq!(state["addresses"][0], *address, "{state:#}");
        let handed = cfg!(unix) && !giong.is_empty();
        let sockets = state["listen"].as_array().unwrap().len();
        assert_eq!(sockets, usize::from(handed), "{state:#}");
        let ready = dev.events("ready");
        let line = ready.last().unwrap()["message"].as_str().unwrap();
        assert!(line.contains(&format!("http://{address}")), "{line}");

        let third = free_port();
        let taken = TcpListener::bind(("127.0.0.1", third)).unwrap();
        dir.write(file, &listen(third));
        let v = dev.wait(1);
        assert_eq!(v["findings"][0]["code"], "GIONG-E5014", "{v:#}");
        assert_eq!(body_of(second), None, "the old address still answers");
        drop(taken);
        dir.write("app/src/main.rs", &service("\"two\".into()"));
        dev.wait(0);
        dev.answers(third, "two");
    }
}

/// Cargo 1.99 and later compiles without its incremental cache when `CI` is
/// set, as the shell of an agent may have it: the builds of `giong dev` keep
/// it, unless the project turned it off itself.
#[test]
fn a_shell_with_ci_set_still_builds_incrementally() {
    if !toolchain("a_shell_with_ci_set_still_builds_incrementally") {
        return;
    }
    for (profile, incremental) in [("", true), ("[profile.dev]\nincremental = false\n", false)] {
        let dir = TempDir::new("layout-ci");
        let port = free_port();
        dir.write("app/.env", &listen(port));
        dir.write("app/Cargo.toml", &alone("app", profile));
        dir.write("app/src/main.rs", &service("\"one\".into()"));
        let dev = Dev {
            dir: &dir,
            at: "app",
        };
        let start = dev.giong("app", &["dev", "--background"]).env("CI", "1");
        start.run().expect_code(0);
        dev.answers(port, "one");
        let cache = std::fs::read_dir(dir.join("app/target/debug/incremental"));
        let kept = cache.is_ok_and(|mut entries| entries.next().is_some());
        assert_eq!(kept, incremental, "with {profile:?}: {}", dev.log());
    }
}
