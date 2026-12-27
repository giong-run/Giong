//! What the build sandbox knows of a project, and what cargo says of one:
//! with the sandbox a build goes, or fails, as it does without it, also in a
//! `giong dev` whose project changes under it.

use std::process::Command;
use std::time::Duration;

use giong_json::Value;

use crate::build_sandbox::sandbox_here;
use crate::dev_layouts::*;
use crate::harness::*;

/// `giong dev` in `at`, with the sandbox as the variable says, or the project
/// without one.
fn start<'a>(dir: &'a TempDir, at: &'static str, sandbox: Option<&str>) -> (Dev<'a>, Out) {
    let dev = Dev { dir, at };
    let start = dev.giong(at, &["dev", "--background"]);
    let start = match sandbox {
        Some(on) => start.env("GIONG_BUILD_SANDBOX", on),
        None => start.env_remove("GIONG_BUILD_SANDBOX"),
    };
    let out = start.run();
    (dev, out)
}

fn word(w: &str) -> String {
    format!("pub const WORD: &str = \"{w}\";\n")
}

/// Where the parts of a project are, and with that what the sandbox lets a
/// build read and write, is in many places besides the manifests of its
/// packages. `giong dev` follows each of them from one build to the next.
#[test]
fn a_project_that_changes_under_giong_dev_builds_in_the_sandbox() {
    if !sandbox_here("a_project_that_changes_under_giong_dev_builds_in_the_sandbox") {
        return;
    }
    for sandbox in ["0", "1"] {
        let dir = TempDir::new("sandbox-layouts");
        let port = free_port();
        // Beside the project: of a workspace of its own, by path, and two by
        // a patch.
        let group = |version: &str| {
            dir.write(
                "group/Cargo.toml",
                &format!(
                    "[workspace]\nmembers = [\"one\"]\n[workspace.package]\nversion = \"{version}\"\n"
                ),
            );
        };
        group("0.1.0");
        dir.write(
            "group/one/Cargo.toml",
            &member("one", "").replace("version = \"0.1.0\"", "version.workspace = true"),
        );
        dir.write(
            "group/one/src/lib.rs",
            "pub const VERSION: &str = env!(\"CARGO_PKG_VERSION\");\n",
        );
        for (package, words) in [
            ("shared", ["a", "b"]),
            ("giong-e2e-patched", ["c", "d"]),
            ("giong-e2e-other", ["e", "f"]),
        ] {
            for w in words {
                dir.write(&format!("{w}/Cargo.toml"), &member(package, ""));
                dir.write(&format!("{w}/src/lib.rs"), &word(w));
            }
        }
        let root = |members: &str, shared: &str, patched: &str| {
            dir.write(
                "ws/Cargo.toml",
                &format!(
                    "[workspace]\nresolver = \"2\"\nmembers = [{members}]\n\
                     [workspace.dependencies]\nshared = {{ path = \"../{shared}\" }}\n\
                     [patch.crates-io]\ngiong-e2e-patched = {{ path = \"../{patched}\" }}\n"
                ),
            );
        };
        let config = |other: &str, more: &str| {
            dir.write(
                "ws/.cargo/config.toml",
                &format!(
                    "[net]\noffline = true\n\
                     [patch.crates-io]\ngiong-e2e-other = {{ path = \"../{other}\" }}\n{more}"
                ),
            );
        };
        let members = "\"crates/api\", \"libs/*\"";
        root(members, "a", "c");
        config("e", "");
        dir.write(
            "ws/crates/api/Cargo.toml",
            &member(
                "api",
                "[dependencies]\none = { path = \"../../../group/one\" }\n\
                 shared.workspace = true\n\
                 giong-e2e-patched = \"0.1\"\ngiong-e2e-other = \"0.1\"\n",
            ),
        );
        dir.write("ws/libs/first/Cargo.toml", &member("first", ""));
        dir.write("ws/libs/first/src/lib.rs", "");
        let answer = |more: &str| {
            dir.write(
                "ws/crates/api/src/main.rs",
                &service(&format!(
                    "[one::VERSION, shared::WORD, giong_e2e_patched::WORD, \
                     giong_e2e_other::WORD, {more}].join(\" \")"
                )),
            );
        };
        answer("\"\"");
        // A file with secrets: the directories above it are opened one entry
        // at a time.
        dir.write("ws/crates/api/.env", &listen(port));

        let (dev, out) = start(&dir, "ws/crates/api", Some(sandbox));
        out.expect_code(0);
        dev.answers(port, "0.1.0 a c e ");
        // Of somebody else's workspace.
        group("0.2.0");
        dev.wait(0);
        dev.answers(port, "0.2.0 a c e ");
        // Of the project's, whose root has no package.
        root(members, "b", "c");
        dev.wait(0);
        dev.answers(port, "0.2.0 b c e ");
        root(members, "b", "d");
        dev.wait(0);
        dev.answers(port, "0.2.0 b d e ");
        // A new member by a pattern, and one by its name: nothing in the root's
        // directory is new.
        dir.write("ws/libs/new/Cargo.toml", &member("new", ""));
        dir.write("ws/libs/new/src/lib.rs", "");
        dev.wait(0);
        dir.write("ws/crates/newer/Cargo.toml", &member("newer", ""));
        dir.write("ws/crates/newer/src/lib.rs", "");
        root(&format!("{members}, \"crates/newer\""), "b", "d");
        dev.wait(0);
        // A new file in a new directory.
        dir.write("ws/crates/data/x.txt", "x");
        answer("include_str!(\"../../data/x.txt\")");
        dev.wait(0);
        dev.answers(port, "0.2.0 b d e x");
        // cargo's configuration.
        config("f", "");
        dev.wait(0);
        dev.answers(port, "0.2.0 b d f x");
        config("f", "[build]\ntarget-dir = \"../made\"\n");
        answer("\"moved\"");
        dev.wait(0);
        dev.answers(port, "0.2.0 b d f moved");
        // What marks a directory as one that can be made again is there again
        // after `cargo clean`.
        let tag = dir.join("made/CACHEDIR.TAG");
        assert!(tag.exists());
        std::fs::remove_dir_all(dir.join("made")).unwrap();
        answer("\"cleaned\"");
        dev.wait(0);
        dev.answers(port, "0.2.0 b d f cleaned");
        assert!(tag.exists(), "with the sandbox at {sandbox}");
    }
}

/// `v` without what differs from one run to the next, and without the fixes,
/// which name the sandbox.
fn said(v: &Value) -> Value {
    match v {
        Value::Array(all) => Value::Array(all.iter().map(said).collect()),
        Value::Object(of) => {
            let kept = |k: &str| !["fix", "at", "stopped_pid"].contains(&k);
            let of = of.iter().filter(|(k, _)| kept(k));
            Value::Object(of.map(|(k, v)| (k.clone(), said(v))).collect())
        }
        v => v.clone(),
    }
}

/// A package beside the project, a dependency's dependency, whose Cargo.toml
/// cargo cannot read: the failure has the place and cargo's words, and the
/// save that mends it is seen, although no build has named that directory yet.
#[test]
fn a_manifest_that_cargo_cannot_read_is_told_as_without_the_sandbox() {
    if !sandbox_here("a_manifest_that_cargo_cannot_read_is_told_as_without_the_sandbox") {
        return;
    }
    let dir = TempDir::new("sandbox-broken");
    let port = free_port();
    dir.write("app/.env", &listen(port));
    let depends = "[dependencies]\nshared = { path = \"../shared\" }\n";
    // The variable decides, or the project's own line does.
    let line = |on: &str| {
        let line = format!("[package.metadata.giong]\nbuild-sandbox = {on}\n");
        alone("app", &format!("{depends}{line}"))
    };
    dir.write("app/src/main.rs", &service("shared::WORD.into()"));
    let deeper = "[dependencies]\ndeeper = { path = \"../deeper\" }\n";
    dir.write("shared/Cargo.toml", &member("shared", deeper));
    dir.write("shared/src/lib.rs", "pub use deeper::WORD;\n");
    dir.write("deeper/src/lib.rs", &word("one"));
    let mut told = Vec::new();
    for (variable, by_the_project) in [
        (Some("0"), "true"),
        (Some("1"), "true"),
        (None, "false"),
        (None, "true"),
    ] {
        dir.write("app/Cargo.toml", &line(by_the_project));
        dir.write("deeper/Cargo.toml", "[package]\nname = deeper\n");
        let _ = std::fs::remove_file(dir.join("app/Cargo.lock"));
        let (dev, out) = start(&dir, "app", variable);
        out.expect_code(1);
        let v = dev.wait(1);
        let first = [&v["data"]["failure"], &v["data"]["build"]["errors"]].map(said);
        dir.write("deeper/Cargo.toml", &member("deeper", ""));
        dev.wait(0);
        dev.answers(port, "one");

        // The project's own, which has the line, once a build has served.
        dir.write(
            "app/Cargo.toml",
            &format!("{}[oops\n", line(by_the_project)),
        );
        let v = dev.wait(1);
        let second = [&v["data"]["failure"], &v["data"]["build"]["errors"]].map(said);
        dir.write("app/Cargo.toml", &line(by_the_project));
        dev.wait(0);
        told.push([first, second]);
    }
    for [first, second] in &told {
        assert_eq!([first, second], [&told[0][0], &told[0][1]]);
    }
    for ([failure, errors], file) in told[0].iter().zip(["deeper/Cargo.toml", "Cargo.toml"]) {
        assert!(
            failure["file"].as_str().unwrap().ends_with(file),
            "{failure:#}"
        );
        assert!(failure["line"].as_u64().unwrap() > 0, "{failure:#}");
        assert!(
            failure["detail"].as_str().unwrap().contains("-->"),
            "{failure:#}"
        );
        assert_eq!(errors.as_u64(), Some(1));
    }
}

/// What cargo says before it compiles anything fails `giong check` and `giong
/// test` with all its reasons, and leaves the other findings, whether cargo
/// colours it or not.
#[test]
fn what_cargo_cannot_resolve_is_told_as_without_the_sandbox() {
    if !sandbox_here("what_cargo_cannot_resolve_is_told_as_without_the_sandbox") {
        return;
    }
    let dir = TempDir::new("sandbox-unresolved");
    dir.write("dep/Cargo.toml", &member("dep", ""));
    dir.write("dep/src/lib.rs", "");
    let depends = "[dependencies]\nmid = { path = \"../mid\" }\n";
    dir.write("app/Cargo.toml", &alone("app", depends));
    dir.write("mid/src/lib.rs", "");
    // Not as cargo fmt has it, where that is installed.
    dir.write("app/src/main.rs", "fn main() {  }\n");
    let formats = Command::new("cargo").args(["fmt", "--version"]).output();
    let formats = formats.unwrap().status.success();
    for (dependency, reason) in [
        ("dep = { path = \"../gone\" }", "/gone"),
        (
            "dep = { path = \"../dep\", version = \"0.7\" }",
            "candidate versions found which didn't match: 0.1.0",
        ),
        (
            "dep = { path = \"../dep\", features = [\"blue\"] }",
            "does not have th",
        ),
    ] {
        let depends = format!("[dependencies]\n{dependency}\n");
        dir.write("mid/Cargo.toml", &member("mid", &depends));
        for words in [&["check"][..], &["check", "--no-clippy"], &["test"]] {
            let told = ["0", "1"].map(|sandbox| {
                let run = giong(words.iter().copied()).arg("--json");
                let run = run.dir(dir.join("app")).timeout(Duration::from_secs(300));
                let run = run.env("CARGO_TERM_COLOR", "always");
                let out = run.env("GIONG_BUILD_SANDBOX", sandbox).run();
                out.expect_code(1);
                said(&out.report(words[0])["findings"])
            });
            let [off, on] = &told;
            let is = |f: &&Value| f["code"] == "GIONG-E5002";
            let cargos = on.as_array().unwrap().iter().find(is);
            let detail = cargos.unwrap_or_else(|| panic!("{words:?}: {on:#}"))["detail"].as_str();
            assert!(detail.unwrap().contains(reason), "{words:?}: {on:#}");
            // Outside, giong test tells of a build that failed in its own way.
            if words[0] == "check" {
                assert_eq!(on, off, "{words:?}");
                assert!(on.as_array().unwrap().len() > 1 || !formats, "{on:#}");
            }
        }
    }
}

/// A manifest that cargo reads only with a flag of the build's is read with it
/// for the sandbox's line too: another project that asks for the sandbox is not
/// built outside.
#[test]
fn a_manifest_that_needs_a_flag_keeps_its_line() {
    if !sandbox_here("a_manifest_that_needs_a_flag_keeps_its_line") {
        return;
    }
    let dir = TempDir::new("sandbox-flagged");
    dir.write("here/Cargo.toml", &alone("here", ""));
    dir.write("here/src/lib.rs", "");
    let line = "[workspace.metadata.giong]\nbuild-sandbox = true\n";
    let root = "[workspace]\nmembers = [\"app\", \"tool\"]\nresolver = \"2\"\n";
    dir.write("ws/Cargo.toml", &format!("{root}{line}"));
    dir.write("ws/tool/Cargo.toml", &member("tool", ""));
    dir.write("ws/tool/src/main.rs", "fn main() {}\n");
    let tool = "[dependencies]\ntool = { path = \"../tool\", artifact = \"bin\" }\n";
    dir.write("ws/app/Cargo.toml", &member("app", tool));
    dir.write("ws/app/src/lib.rs", "");
    let run = |flags: &[&str], sandbox: &[&str]| {
        let words = [&["check", "--no-clippy", "--json"], sandbox, &["--"], flags].concat();
        let run = giong(words).dir(dir.join("here"));
        // A stable cargo takes the flag then.
        let run = run
            .env("RUSTC_BOOTSTRAP", "1")
            .timeout(Duration::from_secs(300));
        run.env_remove("GIONG_BUILD_SANDBOX").run().report("check")
    };
    let code = |v: &Value| v["error"]["code"].clone();
    for manifest in [
        &["--manifest-path", "../ws/app/Cargo.toml"][..],
        &["-m", "../ws/app/Cargo.toml"],
        &["-m../ws/app/Cargo.toml"],
    ] {
        let flags = [&["-Zbindeps"], manifest].concat();
        let v = run(&flags, &[]);
        assert_eq!(code(&v), "GIONG-E5052", "{flags:?}: {v:#}");
        // Without the flag nobody can tell whose line holds.
        let v = run(manifest, &[]);
        assert_eq!(code(&v), "GIONG-E5002", "{manifest:?}: {v:#}");
        // It is this line that stops it.
        let v = run(&flags, &["--no-sandbox"]);
        assert_eq!(v["ok"], true, "{flags:?}: {v:#}");
    }
}

/// The versions that a build takes are those that its flags ask for, also
/// where the sandbox's look at the project comes first and writes Cargo.lock.
#[test]
fn a_flag_that_chooses_versions_does_so_in_the_sandbox() {
    if !sandbox_here("a_flag_that_chooses_versions_does_so_in_the_sandbox") {
        return;
    }
    let dir = TempDir::new("sandbox-versions");
    for (version, needs) in [
        ("1.0.0", ""),
        ("1.1.0", ""),
        ("1.2.0", "rust-version = \"1.999\"\n"),
    ] {
        let at = format!("app/vendor/dep-{version}");
        let manifest = member("dep", needs).replace("0.1.0", version);
        dir.write(&format!("{at}/Cargo.toml"), &manifest);
        dir.write(&format!("{at}/src/lib.rs"), "");
        dir.write(&format!("{at}/.cargo-checksum.json"), "{\"files\":{}}\n");
    }
    dir.write(
        "app/.cargo/config.toml",
        "[source.crates-io]\nreplace-with = \"vendored\"\n\
         [source.vendored]\ndirectory = \"vendor\"\n\
         [resolver]\nincompatible-rust-versions = \"fallback\"\n",
    );
    dir.write(
        "app/Cargo.toml",
        &alone("app", "[dependencies]\ndep = \"1\"\n"),
    );
    dir.write("app/src/lib.rs", "");
    for (flags, version) in [
        (&["--offline"][..], "1.1.0"),
        (&["-Zminimal-versions"], "1.0.0"),
        (&["-Z", "minimal-versions"], "1.0.0"),
        (&["--ignore-rust-version"], "1.2.0"),
    ] {
        for sandbox in ["0", "1"] {
            let _ = std::fs::remove_file(dir.join("app/Cargo.lock"));
            let words = [&["check", "--no-clippy", "--json", "--"], flags].concat();
            let run = giong(words)
                .dir(dir.join("app"))
                .env("RUSTC_BOOTSTRAP", "1");
            let run = run.env("GIONG_BUILD_SANDBOX", sandbox);
            let v = run.timeout(Duration::from_secs(300)).run().report("check");
            assert_eq!(v["ok"], true, "{flags:?} {sandbox}: {v:#}");
            let lock = dir.read("app/Cargo.lock");
            let line = format!("name = \"dep\"\nversion = \"{version}\"\n");
            assert!(lock.contains(&line), "{flags:?} {sandbox}: {lock}");
        }
    }
    // With the lock file in another place, outside the project.
    let config = dir.read("app/.cargo/config.toml");
    let config = format!("{config}lockfile-path = \"../locks/Cargo.lock\"\n");
    dir.write("app/.cargo/config.toml", &config);
    dir.write("locks/none", "");
    for sandbox in ["0", "1"] {
        let run = giong(["check", "--no-clippy", "--json"]).dir(dir.join("app"));
        let run = run.env("GIONG_BUILD_SANDBOX", sandbox);
        let v = run.timeout(Duration::from_secs(300)).run().report("check");
        assert_eq!(v["ok"], true, "{sandbox}: {v:#}");
    }
}

/// `cargo metadata` wants the crates of every platform, and a build only those
/// of its own: one that is there to build offline builds in the sandbox too.
#[test]
fn a_crate_of_another_platform_may_be_missing() {
    use std::io::{BufRead, BufReader, Write};
    if !sandbox_here("a_crate_of_another_platform_may_be_missing") {
        return;
    }
    let dir = TempDir::new("sandbox-platforms");
    // A registry that has the crate and does not hand it out.
    let registry = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let at = format!("http://{}", registry.local_addr().unwrap());
    let config = format!("{{\"dl\":\"{at}/dl\"}}");
    std::thread::spawn(move || {
        for client in registry.incoming().flatten() {
            let mut lines = BufReader::new(&client).lines().map_while(Result::ok);
            let asked = lines.next().unwrap_or_default();
            lines.take_while(|l| !l.is_empty()).for_each(drop);
            let sum = "0".repeat(64);
            let (status, body) = match asked.split(' ').nth(1) {
                Some("/config.json") => ("200 OK", config.clone()),
                Some("/fo/re/foreign") => (
                    "200 OK",
                    format!(
                        "{{\"name\":\"foreign\",\"vers\":\"1.0.0\",\"deps\":[],\"cksum\":\
                         \"{sum}\",\"features\":{{}},\"yanked\":false}}\n"
                    ),
                ),
                _ => ("404 Not Found", String::new()),
            };
            let _ = write!(
                &client,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    dir.write(
        "app/.cargo/config.toml",
        &format!(
            "[source.crates-io]\nreplace-with = \"here\"\n\
             [source.here]\nregistry = \"sparse+{at}/\"\n[net]\nretry = 0\n"
        ),
    );
    let foreign = "[target.'cfg(windows)'.dependencies]\nforeign = \"1\"\n";
    dir.write("app/Cargo.toml", &alone("app", foreign));
    dir.write("app/src/lib.rs", "");
    let run = |flags: &[&str], sandbox: &str| {
        let words = [&["check", "--no-clippy", "--json", "--"], flags].concat();
        let run = giong(words).dir(dir.join("app"));
        let run = run.env("CARGO_HOME", dir.join("cargo"));
        let run = run
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1");
        let run = run.env("GIONG_BUILD_SANDBOX", sandbox);
        run.timeout(Duration::from_secs(300)).run().report("check")
    };
    for sandbox in ["0", "1"] {
        let _ = std::fs::remove_file(dir.join("app/Cargo.lock"));
        let v = run(&[], sandbox);
        assert_eq!(v["ok"], true, "{sandbox}: {v:#}");
        let v = run(&["--offline"], sandbox);
        assert_eq!(v["ok"], true, "{sandbox}: {v:#}");
        // One of the platform that it is for may not.
        let v = run(&["--target", "x86_64-pc-windows-gnu"], sandbox);
        assert_eq!(v["ok"], false, "{sandbox}: {v:#}");
        assert!(v.to_string().contains("foreign"), "{sandbox}: {v:#}");
        let fetch = v["findings"].to_string().contains("run cargo fetch");
        assert_eq!(fetch, sandbox == "1", "{v:#}");
    }
}

/// What the compiler says of itself cargo keeps in the target directory, and
/// writes it there again only after it had to ask. The cargo that tells about
/// the project and the one that builds do not make each other ask, whichever
/// command ran before the last one of its kind. And `giong test` looks at the
/// project once for its build and its run.
#[test]
fn what_a_build_in_the_sandbox_asks_is_asked_once() {
    use std::os::unix::fs::PermissionsExt;
    if !sandbox_here("what_a_build_in_the_sandbox_asks_is_asked_once") {
        return;
    }
    let dir = TempDir::new("sandbox-asks");
    dir.write("app/Cargo.toml", &alone("app", ""));
    dir.write("app/src/main.rs", "fn main() {}\n");
    let path = std::env::var_os("PATH").unwrap();
    let cargo = std::env::split_paths(&path)
        .map(|d| d.join("cargo"))
        .find(|p| p.is_file())
        .unwrap();
    let asked = dir.write("asked", "");
    let counts = dir.write(
        "bin/cargo",
        &format!(
            "#!/bin/sh\n[ \"$1\" != metadata ] || echo \"$*\" >>\"{}\"\nexec \"{}\" \"$@\"\n",
            asked.display(),
            cargo.display()
        ),
    );
    std::fs::set_permissions(counts, PermissionsExt::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", dir.join("bin").display(), path.to_string_lossy());
    for words in [
        &["test", "--quick"][..],
        &["check", "--no-clippy"],
        &["check"],
    ] {
        let run = || {
            let run = giong(words.iter().copied()).arg("--json");
            let run = run.dir(dir.join("app")).timeout(Duration::from_secs(300));
            let run = run.env("PATH", path.as_str()).env_remove("GIONG_DRIVER");
            let out = run.env("GIONG_BUILD_SANDBOX", "1").run();
            out.expect_code(0);
            let tool = out.report(words[0])["data"]["tool"].clone();
            let answers = dir.join("app/target/.rustc_info.json");
            let answers = std::fs::metadata(answers).unwrap();
            (answers.modified().unwrap(), tool)
        };
        let before = run();
        dir.write("asked", "");
        assert_eq!(run(), before, "{words:?}");
        let asked = dir.read("asked");
        let looks = asked.lines().filter(|l| !l.contains("--no-deps"));
        // Without clippy it starts again with `cargo check`.
        let again = words == ["check"] && before.1 == "cargo check";
        let want = 1 + usize::from(again);
        assert_eq!(looks.count(), want, "{words:?}: {asked}");
    }
}

/// cargo reads the manifests of packages that the build does not need: of a
/// path dependency that no feature switches on, and of a patch that nothing
/// uses, whether the project has it or cargo's configuration, or a file that
/// this one includes or cargo is given. With the feature the dependency is a
/// part of the build like any other.
#[test]
fn a_package_that_the_build_leaves_out_does_not_stop_it() {
    if !sandbox_here("a_package_that_the_build_leaves_out_does_not_stop_it") {
        return;
    }
    let dir = TempDir::new("sandbox-left-out");
    let optional = "[dependencies]\nextra = { path = \"../group/extra\", optional = true }\n";
    let patch =
        |to: &str| format!("[patch.crates-io]\ngiong-e2e-{to} = {{ path = \"../{to}\" }}\n");
    dir.write(
        "app/Cargo.toml",
        &alone("app", &format!("{optional}{}", patch("one"))),
    );
    dir.write(
        "app/src/main.rs",
        "fn main() {\n    #[cfg(feature = \"extra\")]\n    extra::is_there();\n}\n",
    );
    dir.write(
        "app/.cargo/config.toml",
        &format!(
            "include = [\"../../more/settings.toml\"]\npaths = [\"../four\"]\n\
             [net]\noffline = true\n{}",
            patch("two")
        ),
    );
    dir.write("more/settings.toml", &patch("three").replace("..", "."));
    dir.write("more/given.toml", &patch("five").replace("..", "."));
    for name in ["one", "two", "three", "four", "five"] {
        let package = member(&format!("giong-e2e-{name}"), "");
        dir.write(&format!("{name}/Cargo.toml"), &package);
        dir.write(&format!("{name}/src/lib.rs"), "");
    }
    // In a workspace of its own, whose manifest cargo reads as well: above it,
    // or where it says.
    let group = "[workspace]\nmembers = [\"extra\"]\n[workspace.package]\nversion = \"0.1.0\"\n";
    let extra = member("extra", "").replace("version = \"0.1.0\"", "version.workspace = true");
    dir.write("group/extra/src/lib.rs", "pub fn is_there() {}\n");
    for (at, line) in [("group", ""), ("far", "workspace = \"../../far\"\n")] {
        let _ = std::fs::remove_file(dir.join("group/Cargo.toml"));
        dir.write(
            &format!("{at}/Cargo.toml"),
            &group.replace("\"extra\"", "\"../group/extra\""),
        );
        dir.write(
            "group/extra/Cargo.toml",
            &extra.replacen('\n', &format!("\n{line}"), 1),
        );
        for more in [
            &[][..],
            &["--features", "extra"],
            &["--all-features"],
            &["--config", "../more/given.toml"],
            &["--config=../more/given.toml"],
        ] {
            let words = [&["check", "--no-clippy", "--json", "--"], more].concat();
            let run = giong(words)
                .dir(dir.join("app"))
                .timeout(Duration::from_secs(300));
            let out = run.env("GIONG_BUILD_SANDBOX", "1").run();
            assert_eq!(out.code(), 0, "{}", out.dump());
        }
    }
}

/// What giong knows of a project it hands on in a variable, and Linux takes
/// none of 128 KB: a workspace of hundreds of packages, far down, fits.
#[test]
fn a_workspace_of_hundreds_builds_in_the_sandbox() {
    if !sandbox_here("a_workspace_of_hundreds_builds_in_the_sandbox") {
        return;
    }
    let dir = TempDir::new("sandbox-hundreds");
    let deep = "d".repeat(250);
    dir.write(
        "ws/Cargo.toml",
        &format!("[workspace]\nresolver = \"2\"\nmembers = [\"{deep}/*\"]\n"),
    );
    for i in 0..500 {
        let name = format!("m{i}");
        dir.write(&format!("ws/{deep}/{name}/Cargo.toml"), &member(&name, ""));
        dir.write(&format!("ws/{deep}/{name}/src/lib.rs"), "");
    }
    let run = giong(["check", "--no-clippy", "--json", "--", "-p", "m0"]).dir(dir.join("ws"));
    let run = run.timeout(Duration::from_secs(300));
    let out = run.env("GIONG_BUILD_SANDBOX", "1").run();
    assert_eq!(out.code(), 0, "{}", out.dump());
}
