//! `giong dev` in the layouts a project can have besides one package in one
//! directory: path dependencies outside of it, a workspace with several
//! services, an address that moves, an environment with `CI`. In each, what
//! `giong dev wait` says must be true about the code that answers.
//!
//! As in `dev_ctl`, the services are std-only and every test has its own
//! `GIONG_HOME`. No test sleeps for a build: after a save `giong dev wait`
//! returns once the files as they are serve, or have failed.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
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

pub fn service(answer: &str) -> String {
    format!("{SERVICE}\nfn answer() -> String {{\n    {answer}\n}}\n")
}

/// The Cargo.toml of a package that is no workspace's member.
pub fn alone(name: &str, rest: &str) -> String {
    format!("{}\n[workspace]\n", member(name, rest))
}

pub fn member(name: &str, rest: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}\n")
}

/// A `giong dev` run in `at`, a directory of `dir`, stopped at the end of the
/// test whatever happened.
pub struct Dev<'a> {
    pub dir: &'a TempDir,
    pub at: &'static str,
}

impl Dev<'_> {
    pub fn giong(&self, at: &str, words: &[&str]) -> Run {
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
    pub fn wait(&self, code: i32) -> Value {
        let out = self.giong(self.at, &["dev", "wait"]).run();
        let v = out.report("dev");
        assert_eq!(out.code(), code, "{}\n{}", out.dump(), self.log());
        v
    }

    pub fn log(&self) -> String {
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
    pub fn answers(&self, port: u16, want: &str) {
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
pub fn body_of(port: u16) -> Option<String> {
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

pub fn listen(port: u16) -> String {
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
    if cfg!(windows) {
        // Not cargo, which renames one: Windows refuses that while a virus
        // scanner has a file in it open.
        let tag = std::fs::read_to_string(dir.join("app/target/CACHEDIR.TAG")).unwrap();
        assert!(tag.contains("created by giong"), "{tag}");
    }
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
        assert!(is_free(first), "the old port is not free");
        let state = giong_json::parse(&dir.read("app/.giong/dev.json")).unwrap();
        assert_eq!(state["addresses"][0], *address, "{state:#}");
        let handed = cfg!(unix) && !giong.is_empty();
        let sockets = state["listen"].as_array().unwrap().len();
        assert_eq!(sockets, usize::from(handed), "{state:#}");
        let ready = dev.events("ready");
        let line = ready.last().unwrap()["message"].as_str().unwrap();
        assert!(line.contains(&format!("http://{address}")), "{line}");

        let (taken, third) = held_ports(1);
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

/// What a build reads is watched wherever it is: a file outside the project
/// that `include_str!` names, a directory a build script asks to run again
/// for, code behind a link, a front end's output that git ignores. A save
/// there is built, and `giong dev wait` is true about it.
#[cfg(unix)]
#[test]
fn what_the_build_reads_is_watched_wherever_it_is() {
    if !toolchain("what_the_build_reads_is_watched_wherever_it_is") {
        return;
    }
    let dir = TempDir::new("layout-read");
    let port = free_port();
    let code = |w: &str| format!("pub const WORD: &str = \"{w}\";\n");
    dir.write("app/.env", &listen(port));
    dir.write("app/.gitignore", "/target\n/.giong\n.env\n");
    dir.write("app/web/.gitignore", "dist\n");
    dir.write("app/web/dist/index.html", "page");
    dir.write("shared/greeting.txt", "hello");
    dir.write("proto/a b.proto", "proto");
    dir.write("common/word.rs", &code("code"));
    dir.write("app/Cargo.toml", &alone("app", ""));
    dir.write(
        "app/build.rs",
        "fn main() {\n    println!(\"cargo:rerun-if-changed=../proto\");\n    \
         let text = std::fs::read_to_string(\"../proto/a b.proto\").unwrap();\n    \
         println!(\"cargo:rustc-env=PROTO={text}\");\n}\n",
    );
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::os::unix::fs::symlink(dir.join("common"), dir.join("app/src/common")).unwrap();
    let answer = "format!(\"{} {} {} {}\", include_str!(\"../../shared/greeting.txt\"), \
                  env!(\"PROTO\"), common::word::WORD, include_str!(\"../web/dist/index.html\"))";
    let modules = "mod common {\n    pub mod word;\n}\n";
    dir.write("app/src/main.rs", &(service(answer) + modules));
    let dev = Dev {
        dir: &dir,
        at: "app",
    };
    dev.start();
    dev.answers(port, "hello proto code page");

    dir.write("shared/greeting.txt", "bye");
    dev.wait(0);
    dev.answers(port, "bye proto code page");
    dir.write("proto/a b.proto", "message");
    dev.wait(0);
    dev.answers(port, "bye message code page");
    dir.write("common/word.rs", &code("linked"));
    dev.wait(0);
    dev.answers(port, "bye message linked page");
    // As a front end's build does it: the directory goes, and comes back.
    std::fs::remove_dir_all(dir.join("app/web/dist")).unwrap();
    dir.write("app/web/dist/index.html", "new page");
    dev.wait(0);
    dev.answers(port, "bye message linked new page");

    // What git ignores and the build does not read is no change.
    let builds = dev.events("build").len();
    dir.write("app/web/dist/unused.js", "1");
    dev.wait(0);
    assert_eq!(dev.events("build").len(), builds, "{}", dev.log());
}

/// A build script that writes into `src/` runs again at each build, since
/// what it wrote is newer than its last run. That is no reason to build again
/// when the file holds what it held before.
#[test]
fn a_build_script_that_writes_code_does_not_build_without_end() {
    if !toolchain("a_build_script_that_writes_code_does_not_build_without_end") {
        return;
    }
    let dir = TempDir::new("layout-generated");
    let port = free_port();
    dir.write(".env", &listen(port));
    dir.write("Cargo.toml", &alone("app", ""));
    dir.write("word.txt", "one");
    let script =
        "fn main() {\n    let word = std::fs::read_to_string(\"word.txt\").unwrap();\n    \
                  let code = format!(\"pub const WORD: &str = {word:?};\\n\");\n    \
                  std::fs::write(\"src/word.rs\", code).unwrap();\n}\n";
    dir.write("build.rs", script);
    let main = service("word::WORD.to_string()") + "mod word;\n";
    dir.write("src/main.rs", &main);
    let dev = Dev { dir: &dir, at: "." };
    dev.start();
    // The first wait may build once more, for the file that was new.
    dev.wait(0);
    dev.answers(port, "one");
    let builds = dev.events("build").len();
    assert!(builds <= 4, "{}", dev.log());
    dev.wait(0);
    dev.wait(0);
    assert_eq!(dev.events("build").len(), builds, "{}", dev.log());

    // What the script reads counts, and so does what it makes of it.
    dir.write("word.txt", "two");
    dev.wait(0);
    dev.answers(port, "two");
}

/// A service that writes a file of the project as it starts was started again
/// for it, which wrote the file again.
#[test]
fn a_service_that_writes_a_file_as_it_starts_is_not_started_without_end() {
    if !toolchain("a_service_that_writes_a_file_as_it_starts_is_not_started_without_end") {
        return;
    }
    let dir = TempDir::new("layout-log");
    let port = free_port();
    dir.write(".env", &listen(port));
    dir.write("Cargo.toml", &alone("app", ""));
    let writes = "fn main() {\n    let now = std::time::SystemTime::now();\n    \
                  std::fs::write(\"started.log\", format!(\"{now:?}\")).unwrap();\n";
    let main = |answer| service(answer).replacen("fn main() {\n", writes, 1);
    dir.write("src/main.rs", &main("\"one\".into()"));
    let dev = Dev { dir: &dir, at: "." };
    dev.start();
    let notes = |dev: &Dev| {
        let notes = dev.events("note").into_iter();
        let ours = notes.filter(|n| n["files"][0].as_str().is_some());
        ours.count()
    };
    let start = Instant::now();
    while notes(&dev) == 0 {
        assert!(start.elapsed() < Duration::from_secs(60), "{}", dev.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(advises_to_ignore(&dev), "{}", dev.log());
    // From here on the file is known: neither a look nor a start for another
    // change starts the service for it again.
    dev.wait(0);
    let ready = dev.events("ready").len();
    dev.wait(0);
    assert_eq!(dev.events("ready").len(), ready, "{}", dev.log());
    dir.write("src/main.rs", &main("\"two\".into()"));
    dev.wait(0);
    dev.answers(port, "two");
    dev.wait(0);
    assert_eq!(dev.events("ready").len(), ready + 1, "{}", dev.log());
    // A save of it at another time is a change like any other.
    dir.write("started.log", "by hand");
    dev.wait(0);
    assert_eq!(dev.events("ready").len(), ready + 2, "{}", dev.log());
}

/// A build script that makes a front end's output, which git ignores and the
/// binary has in it. What it writes does not end the build it runs in, which
/// would start it from the beginning, and the build that follows for it keeps
/// the service.
#[test]
fn a_build_script_that_makes_a_front_end_runs_once_for_a_save() {
    if !toolchain("a_build_script_that_makes_a_front_end_runs_once_for_a_save") {
        return;
    }
    let dir = TempDir::new("layout-front-end");
    let port = free_port();
    dir.write(".env", &listen(port));
    dir.write(".gitignore", "/target\n/.giong\n.env\ndist\n");
    dir.write("Cargo.toml", &alone("app", ""));
    dir.write("web/app.ts", "one");
    // Slow enough for a look at the files between two of them.
    let script = "fn main() {\n    println!(\"cargo:rerun-if-changed=web/app.ts\");\n    \
                  let page = std::fs::read_to_string(\"web/app.ts\").unwrap();\n    \
                  std::fs::create_dir_all(\"web/dist\").unwrap();\n    \
                  for name in [\"a\", \"b\", \"c\"] {\n        \
                  std::fs::write(format!(\"web/dist/{name}.js\"), &page).unwrap();\n        \
                  std::thread::sleep(std::time::Duration::from_millis(200));\n    }\n}\n";
    dir.write("build.rs", script);
    let answer = "[include_str!(\"../web/dist/a.js\"), include_str!(\"../web/dist/b.js\"), \
                  include_str!(\"../web/dist/c.js\")].join(\" \")";
    dir.write("src/main.rs", &service(answer));
    let dev = Dev { dir: &dir, at: "." };
    dev.start();
    dev.wait(0);
    dev.answers(port, "one one one");
    let count = |event: &str| dev.events(event).len();
    let restarts = || {
        let ready = dev.events("ready");
        ready.iter().filter(|r| r["kept"] == false).count()
    };
    let started = restarts();

    dir.write("web/app.ts", "two");
    dev.wait(0);
    dev.answers(port, "two two two");
    dev.wait(0);
    assert_eq!(count("build"), count("built"), "{}", dev.log());
    assert_eq!(restarts(), started + 1, "{}", dev.log());
}

/// The same with something else in the output each time, and a script that
/// asks to run again for it: each build is followed by another one, until the
/// output is no longer watched.
#[test]
fn a_front_end_that_differs_at_each_build_does_not_build_without_end() {
    if !toolchain("a_front_end_that_differs_at_each_build_does_not_build_without_end") {
        return;
    }
    let dir = TempDir::new("layout-stamped");
    let port = free_port();
    dir.write(".env", &listen(port));
    dir.write(".gitignore", "/target\n/.giong\n.env\ndist\n");
    dir.write("Cargo.toml", &alone("app", ""));
    dir.write("web/app.ts", "one");
    // It sleeps so that what it writes is newer than its start, whatever the
    // file system's clock: that is why cargo runs it again.
    let script = "fn main() {\n    println!(\"cargo:rerun-if-changed=web\");\n    \
                  let page = std::fs::read_to_string(\"web/app.ts\").unwrap();\n    \
                  let now = std::time::SystemTime::now();\n    \
                  std::thread::sleep(std::time::Duration::from_millis(50));\n    \
                  std::fs::create_dir_all(\"web/dist\").unwrap();\n    \
                  std::fs::write(\"web/dist/a.js\", format!(\"{page} {now:?}\")).unwrap();\n}\n";
    dir.write("build.rs", script);
    dir.write(
        "src/main.rs",
        &service("include_str!(\"../web/dist/a.js\")[..3].into()"),
    );
    let dev = Dev { dir: &dir, at: "." };
    dev.start();
    let noted = |dev: &Dev| dev.events("note").iter().any(|n| n["files"][0].is_string());
    let start = Instant::now();
    while !noted(&dev) {
        assert!(start.elapsed() < Duration::from_secs(60), "{}", dev.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    dev.wait(0);
    let builds = dev.events("build").len();
    dev.wait(0);
    dev.wait(0);
    assert_eq!(dev.events("build").len(), builds, "{}", dev.log());
    // The source of it still counts.
    dir.write("web/app.ts", "two");
    dev.wait(0);
    dev.answers(port, "two");
}

/// A build that no save ends (one that may compile dependencies) can read a
/// save that is taken back before it is over. The files are then again what
/// they were when it began, and still not what it built.
#[test]
fn a_save_taken_back_during_a_build_is_built() {
    if !toolchain("a_save_taken_back_during_a_build_is_built") {
        return;
    }
    let dir = TempDir::new("layout-taken-back");
    let port = free_port();
    let word = |w: &str| {
        dir.write(
            "app/word/src/lib.rs",
            &format!("pub const W: &str = {w:?};\n"),
        )
    };
    // Each build script says that it runs, and waits to be let go. The one of
    // `word` runs before `word` is compiled, and that of the service after.
    let gate = |name: &str| dir.join(format!("gates/{name}"));
    let waits = |name: &str, says: &str| {
        let (at, open) = (
            gate(&format!("{name}-waits")),
            gate(&format!("{name}-goes")),
        );
        format!(
            "fn main() {{\n    println!(\"cargo:rerun-if-changed={{}}\", {:?});\n    {says}\n    \
             std::fs::write({at:?}, \"\").unwrap();\n    \
             while !std::path::Path::new({open:?}).exists() {{\n        \
             std::thread::sleep(std::time::Duration::from_millis(5));\n    }}\n}}\n",
            dir.join("app/Cargo.toml")
        )
    };
    let manifest = alone("app", "[build-dependencies]\nword = { path = \"word\" }");
    dir.write("app/.env", &listen(port));
    dir.write("app/Cargo.toml", &manifest);
    dir.write("app/word/Cargo.toml", &member("word", ""));
    dir.write("app/word/build.rs", &waits("word", ""));
    let says = "println!(\"cargo:rustc-env=W={}\", word::W);";
    dir.write("app/build.rs", &waits("app", says));
    dir.write("app/src/main.rs", &service("env!(\"W\").into()"));
    word("one");
    dir.write("gates/word-goes", "");
    dir.write("gates/app-goes", "");
    let dev = Dev {
        dir: &dir,
        at: "app",
    };
    dev.start();
    dev.wait(0);
    dev.answers(port, "one");

    for file in ["word-goes", "word-waits", "app-goes", "app-waits"] {
        std::fs::remove_file(gate(file)).unwrap();
    }
    let runs = |name: &str| {
        let start = Instant::now();
        while !gate(name).exists() {
            assert!(start.elapsed() < Duration::from_secs(60), "{}", dev.log());
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    dir.write("app/Cargo.toml", &(manifest + "# a change\n"));
    word("two");
    runs("word-waits");
    word("three");
    dir.write("gates/word-goes", "");
    // `word` is compiled by now.
    runs("app-waits");
    word("two");
    dir.write("gates/app-goes", "");
    dev.wait(0);
    dev.answers(port, "two");
}

/// The files that `giong dev` says the project writes itself, once it does.
fn own_files(dev: &Dev) -> Vec<PathBuf> {
    let start = Instant::now();
    loop {
        for note in dev.events("note") {
            let files = note["files"].as_array().into_iter().flatten();
            let files: Vec<_> = files.filter_map(Value::as_str).map(PathBuf::from).collect();
            if !files.is_empty() {
                return files;
            }
        }
        assert!(start.elapsed() < Duration::from_secs(120), "{}", dev.log());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether a note says to list a file in `.gitignore`.
fn advises_to_ignore(dev: &Dev) -> bool {
    let notes = dev.events("note");
    let mut said = notes.iter().filter_map(|n| n["message"].as_str());
    said.any(|m| m.contains(".gitignore"))
}

/// Waits for a file that a program of the test writes.
fn comes(dev: &Dev, file: &Path) {
    let start = Instant::now();
    while !file.exists() {
        assert!(start.elapsed() < Duration::from_secs(60), "{}", dev.log());
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// For a service that writes to a log in its project: `log` adds a line, and
/// `at_end` calls `last` once the service is asked to end, and ends it.
#[cfg(unix)]
const LOGS: &str = r#"
static ENDS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" {
    fn signal(signal: i32, action: usize) -> usize;
}

extern "C" fn ends(_: i32) {
    ENDS.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn at_end(last: impl FnOnce() + Send + 'static) {
    unsafe { signal(15, ends as *const () as usize) };
    std::thread::spawn(move || {
        while !ENDS.load(std::sync::atomic::Ordering::Relaxed) {
            pause(5);
        }
        last();
        std::process::exit(0);
    });
}

fn log(file: &str, line: &str) {
    let mut to = std::fs::File::options().create(true).append(true).open(file).unwrap();
    writeln!(to, "{line}").unwrap();
}

fn pause(ms: u64) {
    std::thread::sleep(std::time::Duration::from_millis(ms));
}
"#;

/// A project whose service does what `main` says first, with [`LOGS`], and
/// shares its sockets with the one before it. Gives what writes its code
/// with another answer. Once it is asked to end it answers nobody: both wait
/// for a request then, and the system gives it to either.
#[cfg(unix)]
fn logging<'a>(dir: &'a TempDir, port: u16, main: &'a str) -> impl Fn(&str) + 'a {
    dir.write(".env", &listen(port));
    let giong = "[dependencies]\ngiong = { path = \"fakegiong\" }\n";
    dir.write("Cargo.toml", &alone("app", giong));
    dir.write("fakegiong/Cargo.toml", &member("giong", ""));
    dir.write("fakegiong/src/lib.rs", "");
    move |answer| {
        let code = service(&format!("{answer:?}.into()"));
        let main = format!("fn main() {{\n    {main}\n");
        let code = code.replacen("fn main() {\n", &main, 1);
        let accepted = "let Ok(mut s) = s else { continue };\n";
        let unless = "if ENDS.load(std::sync::atomic::Ordering::Relaxed) { continue }\n";
        assert!(code.contains(accepted));
        let code = code.replacen(accepted, &format!("{accepted}        {unless}"), 1);
        dir.write("src/main.rs", &(code + LOGS));
    }
}

/// A service that keeps a log in the project writes to it as it ends too,
/// which is after the next one started, when the two share the sockets.
#[cfg(unix)]
#[test]
fn a_service_that_writes_a_file_as_it_ends_is_not_started_without_end() {
    if !toolchain("a_service_that_writes_a_file_as_it_ends_is_not_started_without_end") {
        return;
    }
    let dir = TempDir::new("layout-last-words");
    let port = free_port();
    let main = r#"log("app.log", "starts"); at_end(|| { pause(100); log("app.log", "ends") });"#;
    let answer = logging(&dir, port, main);
    answer("one");
    let dev = Dev { dir: &dir, at: "." };
    dev.start();
    let log = dir.join("app.log");
    assert_eq!(own_files(&dev), [&*log]);
    let v = dev.wait(0);
    let log = log.display().to_string();
    assert_eq!(v["data"]["own_files"], giong_json::json!([log]), "{v:#}");
    let ready = dev.events("ready").len();
    dev.wait(0);
    answer("two");
    dev.wait(0);
    dev.answers(port, "two");
    // The old build has written its last line by the time this one is over.
    while dir.read("app.log").lines().last() != Some("ends") {
        std::thread::sleep(Duration::from_millis(5));
    }
    dev.wait(0);
    assert_eq!(dev.events("ready").len(), ready + 1, "{}", dev.log());
}

/// The same with a service that takes its time to end, and writes nothing
/// before: each start is followed by the last line of the build before it,
/// when that one has been ending for longer than a start takes.
#[cfg(unix)]
#[test]
fn a_service_that_writes_a_file_after_a_long_end_is_not_started_without_end() {
    if !toolchain("a_service_that_writes_a_file_after_a_long_end_is_not_started_without_end") {
        return;
    }
    let dir = TempDir::new("layout-long-end");
    let port = free_port();
    let main = r#"at_end(|| { pause(1700); log("app.log", "closes"); pause(200) });"#;
    let answer = logging(&dir, port, main);
    answer("one");
    let dev = Dev { dir: &dir, at: "." };
    dev.start();
    answer("two");
    let log = dir.join("app.log");
    assert_eq!(own_files(&dev), [&*log]);
    dev.wait(0);
    let ends = || dir.read("app.log").lines().count();
    let (ready, ended) = (dev.events("ready").len(), ends());
    answer("three");
    dev.wait(0);
    dev.answers(port, "three");
    let start = Instant::now();
    while ends() == ended {
        assert!(start.elapsed() < Duration::from_secs(60), "{}", dev.log());
        std::thread::sleep(Duration::from_millis(5));
    }
    dev.wait(0);
    assert_eq!(dev.events("ready").len(), ready + 1, "{}", dev.log());
}

/// The two together: a log for each start, with a last line as that service
/// ends. By then the log is a file like any other, that only changed, and
/// `giong dev wait` has said that the next build serves.
#[cfg(unix)]
#[test]
fn a_service_that_ends_a_log_for_each_start_is_not_started_without_end() {
    if !toolchain("a_service_that_ends_a_log_for_each_start_is_not_started_without_end") {
        return;
    }
    let dir = TempDir::new("layout-log-each");
    let port = free_port();
    dir.write("logs/README", "what the service says");
    let main = r#"let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
    let to = format!("logs/{now}.log");
    log(&to, "starts");
    at_end(move || { pause(300); log(&to, "ends") });"#;
    let answer = logging(&dir, port, main);
    answer("one");
    let dev = Dev { dir: &dir, at: "." };
    dev.start();
    assert_eq!(own_files(&dev), [dir.join("logs")]);
    // Every service but the one that serves has written its last line, and
    // giong dev has looked at it.
    let settle = || {
        let start = Instant::now();
        let logs = || {
            let logs = std::fs::read_dir(dir.join("logs")).unwrap().flatten();
            let texts = logs.map(|f| std::fs::read_to_string(f.path()).unwrap());
            let (ended, open): (Vec<_>, Vec<_>) = texts
                .filter(|text| text.starts_with("starts"))
                .partition(|text| text.ends_with("ends\n"));
            (ended.len(), open.len())
        };
        loop {
            assert!(start.elapsed() < Duration::from_secs(60), "{}", dev.log());
            let before = logs();
            dev.wait(0);
            if before == logs() && before.1 == 1 {
                return dev.events("ready").len();
            }
        }
    };
    let ready = settle();
    answer("two");
    dev.wait(0);
    dev.answers(port, "two");
    assert_eq!(settle(), ready + 1, "{}", dev.log());
    // The directory stands for the files in it.
    let v = dev.wait(0);
    let logs = dir.join("logs").display().to_string();
    assert_eq!(v["data"]["own_files"], giong_json::json!([logs]), "{v:#}");
}

/// A log with another name at each start, the one before it taken away.
#[test]
fn a_service_that_writes_a_new_file_at_each_start_is_not_started_without_end() {
    if !toolchain("a_service_that_writes_a_new_file_at_each_start_is_not_started_without_end") {
        return;
    }
    let dir = TempDir::new("layout-new-logs");
    let port = free_port();
    dir.write(".env", &listen(port));
    dir.write("Cargo.toml", &alone("app", ""));
    dir.write("logs/README", "what the service says");
    let writes =
        "fn main() {\n    for old in std::fs::read_dir(\"logs\").unwrap().flatten() {\n        \
                  if old.path().extension().is_some_and(|e| e == \"log\") {\n            \
                  std::fs::remove_file(old.path()).unwrap();\n        }\n    }\n    \
                  let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();\n    \
                  std::fs::write(format!(\"logs/{now}.log\"), \"starts\").unwrap();\n";
    let main = |answer| service(answer).replacen("fn main() {\n", writes, 1);
    dir.write("src/main.rs", &main("\"one\".into()"));
    let dev = Dev { dir: &dir, at: "." };
    dev.start();
    // Known by the directory they come into.
    assert_eq!(own_files(&dev), [dir.join("logs")]);
    dev.wait(0);
    let ready = dev.events("ready").len();
    dir.write("src/main.rs", &main("\"two\".into()"));
    dev.wait(0);
    dev.answers(port, "two");
    dev.wait(0);
    assert_eq!(dev.events("ready").len(), ready + 1, "{}", dev.log());
    // A file that somebody else makes there is a change like any other.
    dir.write("logs/by-hand.txt", "x");
    dev.wait(0);
    assert_eq!(dev.events("ready").len(), ready + 2, "{}", dev.log());
}

/// What a bundler does: files named by what they hold, a page that names
/// them, and an output directory that is emptied first. The build script asks
/// to run again for that directory, so that a deleted one is made again.
#[test]
fn a_front_end_with_new_names_at_each_build_does_not_build_without_end() {
    if !toolchain("a_front_end_with_new_names_at_each_build_does_not_build_without_end") {
        return;
    }
    let dir = TempDir::new("layout-hashed");
    let port = free_port();
    dir.write(".env", &listen(port));
    dir.write(".gitignore", "/target\n/.giong\n.env\ndist\n");
    dir.write("Cargo.toml", &alone("app", ""));
    dir.write("web/app.ts", "one");
    // It sleeps so that what it writes is newer than its start, and for a look
    // at the files while it runs, which must not end it.
    let script = "fn main() {\n    println!(\"cargo:rerun-if-changed=web/app.ts\");\n    \
                  println!(\"cargo:rerun-if-changed=web/dist\");\n    \
                  let page = std::fs::read_to_string(\"web/app.ts\").unwrap();\n    \
                  let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();\n    \
                  std::thread::sleep(std::time::Duration::from_millis(50));\n    \
                  let _ = std::fs::remove_dir_all(\"web/dist\");\n    \
                  std::fs::create_dir_all(\"web/dist/assets\").unwrap();\n    \
                  std::fs::write(format!(\"web/dist/assets/index-{now}.js\"), &page).unwrap();\n    \
                  std::fs::write(\"web/dist/index.html\", format!(\"{page} {now}\")).unwrap();\n    \
                  std::thread::sleep(std::time::Duration::from_millis(200));\n}\n";
    dir.write("build.rs", script);
    let answer = "include_str!(\"../web/dist/index.html\")[..3].into()";
    dir.write("src/main.rs", &service(answer));
    let dev = Dev { dir: &dir, at: "." };
    dev.start();
    let page = dir.join("web/dist/index.html");
    assert!(own_files(&dev).contains(&page), "{}", dev.log());
    // Git ignores it already.
    assert!(!advises_to_ignore(&dev), "{}", dev.log());
    dev.wait(0);
    let count = |event: &str| dev.events(event).len();
    let builds = count("build");
    // None was ended by what its own script wrote.
    assert_eq!(builds, count("built"), "{}", dev.log());
    dev.wait(0);
    assert_eq!(count("build"), builds, "{}", dev.log());
    dir.write("web/app.ts", "two");
    dev.wait(0);
    dev.answers(port, "two");
    dev.wait(0);
    assert_eq!(count("build"), builds + 1, "{}", dev.log());
    assert_eq!(count("built"), builds + 1, "{}", dev.log());
}

/// A statement that leaves one more file in `dir` each time it runs. The number
/// of the process alone may be that of one before it, on Windows most of all.
fn leaves_a_file_in(dir: &Path) -> String {
    format!(
        "let at = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();\n    \
         let name = format!(\"{{}}-{{at}}\", std::process::id());\n    \
         std::fs::write(std::path::Path::new({dir:?}).join(name), \"\").unwrap();"
    )
}

/// Somebody who saves a page again and again while a slow service starts:
/// each save falls into a start, as what the service writes itself does, and
/// each is served all the same.
#[test]
fn saves_that_all_fall_into_a_start_are_served() {
    if !toolchain("saves_that_all_fall_into_a_start_are_served") {
        return;
    }
    let dir = TempDir::new("layout-busy");
    let port = free_port();
    dir.write("app/.env", &listen(port));
    dir.write("app/Cargo.toml", &alone("app", ""));
    dir.write("app/page.txt", "first");
    dir.write("starts/none", "");
    // It says that it has read the page, outside of the project.
    let starts = format!(
        "fn main() {{\n    let page = std::fs::read_to_string(\"page.txt\").unwrap();\n    \
         PAGE.set(page).unwrap();\n    {}\n    \
         std::thread::sleep(std::time::Duration::from_millis(700));\n",
        leaves_a_file_in(&dir.join("starts"))
    );
    let main = service("PAGE.get().unwrap().clone()").replacen("fn main() {\n", &starts, 1)
        + "static PAGE: std::sync::OnceLock<String> = std::sync::OnceLock::new();\n";
    dir.write("app/src/main.rs", &main);
    let dev = Dev {
        dir: &dir,
        at: "app",
    };
    dev.start();
    let starts = || std::fs::read_dir(dir.join("starts")).unwrap().count();
    let begun = Instant::now();
    let (first, mut saves, mut pause) = (starts(), 0, Duration::ZERO);
    while starts() < first + 9 {
        assert!(begun.elapsed() < Duration::from_secs(120), "{}", dev.log());
        saves += 1;
        let saved = Instant::now();
        dir.write("app/page.txt", &format!("save {saves}"));
        std::thread::sleep(Duration::from_millis(400));
        pause = pause.max(saved.elapsed());
    }
    dev.wait(0);
    if pause > Duration::from_secs(1) {
        // `giong dev` waits for a save for a few seconds only.
        eprintln!("SKIP: the machine stopped for {pause:?}, and nobody saved meanwhile");
        return;
    }
    // The last one right after a service has read the page.
    let last = starts();
    dir.write("app/page.txt", "nearly the last");
    while starts() == last {
        assert!(begun.elapsed() < Duration::from_secs(120), "{}", dev.log());
        std::thread::sleep(Duration::from_millis(5));
    }
    dir.write("app/page.txt", "the last");
    dev.wait(0);
    dev.answers(port, "the last");
    assert_eq!(dev.wait(0)["data"]["own_files"], giong_json::json!([]));
}

/// The same with the code of the service, which no service writes: nothing
/// waits for another save then, however many of them fall into a start.
#[test]
fn code_that_is_saved_in_every_start_is_no_work_of_the_service() {
    if !toolchain("code_that_is_saved_in_every_start_is_no_work_of_the_service") {
        return;
    }
    let dir = TempDir::new("layout-code-in-starts");
    let port = free_port();
    dir.write("app/.env", &listen(port));
    dir.write("app/Cargo.toml", &alone("app", ""));
    // It says that it starts, and does so once the next one is saved.
    let save = |n: u32| {
        let starts = format!(
            "fn main() {{\n    std::fs::write({:?}, \"\").unwrap();\n    \
             while !std::path::Path::new({:?}).exists() {{\n        \
             std::thread::sleep(std::time::Duration::from_millis(2));\n    }}\n",
            dir.join(format!("starts-{n}")),
            dir.join(format!("saved-{}", n + 1)),
        );
        let code = service(&format!("\"{n}\".into()"));
        dir.write(
            "app/src/main.rs",
            &code.replacen("fn main() {\n", &starts, 1),
        );
        dir.write(&format!("saved-{n}"), "");
    };
    save(0);
    dir.write("saved-1", "");
    let dev = Dev {
        dir: &dir,
        at: "app",
    };
    dev.start();
    dev.wait(0);
    save(1);
    for n in 1..7 {
        comes(&dev, &dir.join(format!("starts-{n}")));
        save(n + 1);
    }
    dir.write("saved-8", "");
    let own = &dev.wait(0)["data"]["own_files"];
    assert_eq!(own, &giong_json::json!([]), "{}", dev.log());
    dev.answers(port, "7");
    let notes = dev.events("note");
    let mut said = notes.iter().filter_map(|n| n["message"].as_str());
    assert!(!said.any(|m| m.contains("waiting")), "{}", dev.log());
}

/// Holds the lock that cargo takes on a build directory while it builds.
#[allow(clippy::incompatible_msrv)] // The tests need a newer compiler.
fn hold_builds(target: &Path) -> Vec<std::fs::File> {
    // The second one before cargo 1.100.
    let names = [".cargo-build-lock", ".cargo-lock"].iter();
    let files = names.filter_map(|name| {
        let path = target.join("debug").join(name);
        std::fs::File::options().write(true).open(path).ok()
    });
    let files: Vec<_> = files.collect();
    assert!(!files.is_empty(), "no lock in {}", target.display());
    for file in &files {
        file.lock().unwrap();
    }
    files
}

/// Saves that fall into starts, up to the one that `giong dev` waits for
/// another save after, then one that gives up the build which follows. That
/// one is nobody's but a person's, so the next one is served, though it falls
/// into a start as well.
#[test]
fn a_save_that_gives_up_a_build_is_no_work_of_the_service() {
    if !toolchain("a_save_that_gives_up_a_build_is_no_work_of_the_service") {
        return;
    }
    let dir = TempDir::new("layout-given-up");
    let port = free_port();
    dir.write("app/.env", &listen(port));
    dir.write("app/Cargo.toml", &alone("app", ""));
    let page = |text: &str| dir.write("app/page.txt", text);
    page("first");
    dir.write("starts/free", "");
    // It says that it has read the page, and starts once there is a new one.
    let starts = format!(
        "fn main() {{\n    let starts = std::path::Path::new({:?});\n    \
         let read = || std::fs::read_to_string(\"page.txt\").unwrap();\n    \
         let page = PAGE.get_or_init(read);\n    {}\n    \
         while read() == *page && !starts.join(\"free\").exists() {{\n        \
         std::thread::sleep(std::time::Duration::from_millis(2));\n    }}\n",
        dir.join("starts"),
        leaves_a_file_in(&dir.join("starts"))
    );
    let main = service("PAGE.get().unwrap().clone()").replacen("fn main() {\n", &starts, 1)
        + "static PAGE: std::sync::OnceLock<String> = std::sync::OnceLock::new();\n";
    dir.write("app/src/main.rs", &main);
    let dev = Dev {
        dir: &dir,
        at: "app",
    };
    dev.start();
    dev.wait(0);
    dev.answers(port, "first");
    std::fs::remove_file(dir.join("starts/free")).unwrap();

    let begun = Instant::now();
    let until = |done: &dyn Fn() -> bool| {
        while !done() {
            assert!(begun.elapsed() < Duration::from_secs(120), "{}", dev.log());
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let started = || std::fs::read_dir(dir.join("starts")).unwrap().count();
    let builds = || dev.events("build").len();
    let waits = || {
        let notes = dev.events("note");
        let mut said = notes.iter().filter_map(|n| n["message"].as_str());
        said.any(|m| m.contains("waiting"))
    };
    let (mut starts, mut saves) = (started(), 0);
    page("save 0");
    let held = loop {
        until(&|| started() > starts);
        starts = started();
        // No build runs, and the next one is held.
        let held = hold_builds(&dir.join("app/target"));
        let builds_before = builds();
        saves += 1;
        page(&format!("save {saves}"));
        until(&|| builds() > builds_before);
        if waits() {
            break held;
        }
    };
    let builds_before = builds();
    page("given up for");
    until(&|| builds() > builds_before);
    drop(held);
    until(&|| started() > starts);
    page("the last");
    dir.write("starts/free", "");
    dev.wait(0);
    dev.answers(port, "the last");
    assert_eq!(dev.wait(0)["data"]["own_files"], giong_json::json!([]));
}

/// The service reads a save as it starts, and the save is taken back before
/// it serves: the file is again what it was at the last build, and still not
/// what the service has. A start of over a second is one that a save may end.
#[test]
fn a_save_taken_back_while_the_service_starts_is_served() {
    if !toolchain("a_save_taken_back_while_the_service_starts_is_served") {
        return;
    }
    let dir = TempDir::new("layout-taken-back-start");
    let port = free_port();
    dir.write("app/.env", &listen(port));
    dir.write("app/Cargo.toml", &alone("app", ""));
    let page = |text: &str| dir.write("app/page.txt", text);
    page("one");
    let gate = |name: &str| dir.join(format!("gates/{name}"));
    let starts = format!(
        "fn main() {{\n    let gates = std::path::Path::new({:?});\n    \
         let wait = |name: &str| while !gates.join(name).exists() {{\n        \
         std::thread::sleep(std::time::Duration::from_millis(2));\n    }};\n    \
         std::fs::write(gates.join(\"runs\"), \"\").unwrap();\n    wait(\"may-read\");\n    \
         PAGE.set(std::fs::read_to_string(\"page.txt\").unwrap()).unwrap();\n    \
         std::fs::write(gates.join(\"has-read\"), \"\").unwrap();\n    wait(\"may-serve\");\n",
        dir.join("gates")
    );
    let main = service("PAGE.get().unwrap().clone()").replacen("fn main() {\n", &starts, 1)
        + "static PAGE: std::sync::OnceLock<String> = std::sync::OnceLock::new();\n";
    dir.write("app/src/main.rs", &main);
    dir.write("gates/may-read", "");
    dir.write("gates/may-serve", "");
    let dev = Dev {
        dir: &dir,
        at: "app",
    };
    dev.start();
    dev.wait(0);
    dev.answers(port, "one");
    for file in ["runs", "may-read", "has-read", "may-serve"] {
        std::fs::remove_file(gate(file)).unwrap();
    }
    page("two");
    comes(&dev, &gate("runs"));
    page("three");
    dir.write("gates/may-read", "");
    comes(&dev, &gate("has-read"));
    page("two");
    std::thread::sleep(Duration::from_millis(1500));
    dir.write("gates/may-serve", "");
    dev.wait(0);
    dev.answers(port, "two");
}

/// `.env` as a link to a file that several checkouts share, made while
/// `giong dev` runs: it is read at once, and so is each save behind it.
#[cfg(unix)]
#[test]
fn a_dotenv_that_becomes_a_link_is_read_and_watched() {
    if !toolchain("a_dotenv_that_becomes_a_link_is_read_and_watched") {
        return;
    }
    let dir = TempDir::new("layout-env-link");
    let port = free_port();
    dir.write("app/.env.example", &listen(port));
    dir.write("app/Cargo.toml", &alone("app", ""));
    let word = "std::env::var(\"SETTING\").unwrap_or(\"none\".into())";
    dir.write("app/src/main.rs", &service(word));
    dir.write("shared/env", "SETTING=one\n");
    let dev = Dev {
        dir: &dir,
        at: "app",
    };
    dev.start();
    dev.wait(0);
    dev.answers(port, "none");
    let env = dir.join("app/.env");
    std::os::unix::fs::symlink("../shared/env", &env).unwrap();
    dev.wait(0);
    dev.answers(port, "one");
    dir.write("shared/env", "SETTING=two\n");
    dev.wait(0);
    dev.answers(port, "two");
    // A file in its place, and the link again.
    std::fs::remove_file(&env).unwrap();
    dir.write("app/.env", "SETTING=three\n");
    dev.wait(0);
    dev.answers(port, "three");
    std::fs::remove_file(&env).unwrap();
    std::os::unix::fs::symlink("../shared/env", &env).unwrap();
    dev.wait(0);
    dev.answers(port, "two");
    dir.write("shared/env", "SETTING=four\n");
    dev.wait(0);
    dev.answers(port, "four");
    std::fs::remove_file(&env).unwrap();
    dev.wait(0);
    dev.answers(port, "none");
    assert_eq!(dev.events("build").len(), 1, "{}", dev.log());
}

/// The watcher of a front end empties `dist` while the build that has it in
/// the binary ends, and writes it again after: the build that read it is over
/// by then, and the new page is no less a change.
#[test]
fn a_file_that_was_away_when_the_build_ended_is_watched() {
    if !toolchain("a_file_that_was_away_when_the_build_ended_is_watched") {
        return;
    }
    let dir = TempDir::new("layout-away");
    let port = free_port();
    dir.write("app/.env", &listen(port));
    dir.write("app/.gitignore", "/target\n/.giong\n.env\ndist\n");
    dir.write("app/Cargo.toml", &alone("app", ""));
    dir.write("app/dist/index.html", "one");
    // The service takes the page away as it starts, the first time.
    let takes = format!(
        "fn main() {{\n    if std::fs::remove_file({:?}).is_ok() {{\n        \
         std::fs::remove_file(\"dist/index.html\").unwrap();\n    }}\n",
        dir.write("once", "")
    );
    let main = service("include_str!(\"../dist/index.html\").into()");
    dir.write(
        "app/src/main.rs",
        &main.replacen("fn main() {\n", &takes, 1),
    );
    let dev = Dev {
        dir: &dir,
        at: "app",
    };
    dev.start();
    dev.answers(port, "one");
    let start = Instant::now();
    while dev.events("watching").is_empty() {
        assert!(start.elapsed() < Duration::from_secs(60), "{}", dev.log());
        std::thread::sleep(Duration::from_millis(5));
    }
    dir.write("app/dist/index.html", "two");
    dev.wait(0);
    dev.answers(port, "two");
}
