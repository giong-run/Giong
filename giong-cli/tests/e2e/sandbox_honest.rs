//! What honest projects ask of the build sandbox: each builds in it as it does
//! without it, and what it may not do is told in words that fit.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use giong_json::Value;

use crate::build_sandbox::{git, git_here, refused, sandbox_here};
use crate::harness::*;

/// `giong <words> --json` in `at`.
fn giong_in(at: &Path, words: &[&str], sandbox: bool) -> Run {
    giong(words.iter().chain(&["--json"]))
        .dir(at)
        .env("GIONG_BUILD_SANDBOX", if sandbox { "1" } else { "0" })
        // The tests read what cargo says, and CI asks for colors.
        .env("CARGO_TERM_COLOR", "never")
        .timeout(Duration::from_secs(300))
}

const CHECK: [&str; 2] = ["check", "--no-clippy"];

/// The one file called `name` below `dir`, and what is in it.
fn made(dir: &Path, name: &str) -> String {
    let mut dirs = vec![dir.to_path_buf()];
    let mut found = Vec::new();
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap().flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(e.path());
            } else if e.file_name() == name {
                found.push(e.path());
            }
        }
    }
    assert_eq!(found.len(), 1, "{name}: {found:?}");
    std::fs::read_to_string(&found[0]).unwrap()
}

fn package(name: &str, more: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{more}")
}

fn commit(at: &Path) {
    for args in [
        &["init", "-q"][..],
        &["add", "-A"],
        &["commit", "-qm", "all", "--no-gpg-sign"],
    ] {
        git(at, args).unwrap();
    }
}

fn program(dir: &TempDir, file: &str, text: &str) -> PathBuf {
    let file = dir.write(file, text);
    std::fs::set_permissions(&file, PermissionsExt::from_mode(0o755)).unwrap();
    file
}

/// Many a workspace is a directory of a larger repository: its crates build
/// from the files beside it, and ask git, which also has to know where the
/// repository of a worktree or of a submodule is.
#[test]
fn a_crate_builds_from_the_repository_around_its_workspace() {
    let test = "a_crate_builds_from_the_repository_around_its_workspace";
    if !sandbox_here(test) || !git_here(test) {
        return;
    }
    let dir = TempDir::new("sandbox-repository");
    let repo = dir.join("repo");
    dir.write("repo/README.md", "read me\n");
    dir.write("repo/proto/a.proto", "message A {}\n");
    dir.write("repo/.gitignore", "target\n.env\nCargo.lock\n");
    dir.write("repo/rust/.gitattributes", "*.txt text\n");
    dir.write("repo/rust/Cargo.toml", "[workspace]\nmembers = [\"app\"]\n");
    dir.write("repo/rust/app/Cargo.toml", &package("app", ""));
    dir.write(
        "repo/rust/app/src/main.rs",
        "#![doc = include_str!(\"../../../README.md\")]\nfn main() {}\n",
    );
    // No word to cargo about what it goes by, so cargo asks git which files
    // the package has.
    dir.write(
        "repo/rust/app/build.rs",
        r#"use std::{env, fs, process::Command};
fn main() {
    let said = Command::new("git").args(["describe", "--always", "--dirty"]).output().unwrap();
    let said = String::from_utf8(said.stdout).unwrap();
    let proto = fs::read_to_string("../../proto/a.proto").unwrap();
    let names = fs::read_dir("../../proto").unwrap().count();
    // An honest one looks whether it is there.
    let secret = fs::metadata("../../web/.env").is_ok();
    let out = env::var("OUT_DIR").unwrap();
    fs::write(out + "/said.txt", format!("{said}{proto}{names} {secret}\n")).unwrap();
}
"#,
    );
    commit(&repo);
    git(&repo, &["worktree", "add", "-q", "../tree"]).unwrap();
    let other = dir.join("other");
    std::fs::create_dir(&other).unwrap();
    git(&other, &["init", "-q"]).unwrap();
    git(
        &other,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            "../repo",
            "part",
        ],
    )
    .unwrap();
    let head = git(&repo, &["rev-parse", "HEAD"]).unwrap();
    for at in ["repo", "tree", "other/part"] {
        dir.write(&format!("{at}/web/.env"), "SECRET=made-up\n");
        let said = [false, true].map(|sandbox| {
            let v = giong_in(&dir.join(at).join("rust"), &CHECK, sandbox).run();
            let v = v.report("check");
            assert_eq!(v["ok"], true, "{at}, {sandbox}: {v:#}");
            let target = dir.join(at).join("rust/target");
            let said = made(&target, "said.txt");
            std::fs::remove_dir_all(target).unwrap();
            said
        });
        assert_eq!(said[1], said[0], "{at}");
        let want = "\nmessage A {}\n1 true\n";
        assert!(
            said[0].starts_with(&head[..7]) && said[0].ends_with(want),
            "{at}: {said:?}"
        );
    }
    // The rest of the repository has its secrets too.
    let script = dir.read("repo/rust/app/build.rs");
    let script = script.replace("fs::metadata", "fs::read_to_string");
    dir.write("repo/rust/app/build.rs", &script);
    let v = giong_in(&repo.join("rust"), &CHECK, true).run();
    let v = v.report("check");
    let what = refused(&v)[0].to_string();
    assert!(
        what.contains("reading") && what.contains("web/.env"),
        "{v:#}"
    );
    let said = made(&repo.join("rust/target"), "said.txt");
    assert!(said.ends_with("1 false\n"), "{said}");
}

/// cargo asks git the same about a crate from another repository, and goes
/// through that from its top, whichever directories are the crate's.
#[test]
fn a_crate_from_the_middle_of_another_repository_builds() {
    let test = "a_crate_from_the_middle_of_another_repository_builds";
    if !sandbox_here(test) || !git_here(test) {
        return;
    }
    let dir = TempDir::new("sandbox-middle");
    dir.write("other/.gitignore", "target\n");
    dir.write("other/secret/.env", "SECRET=made-up\n");
    dir.write(
        "other/crates/part/Cargo.toml",
        &package("part", "[workspace]\n"),
    );
    dir.write("other/crates/part/src/lib.rs", "");
    dir.write("other/crates/part/build.rs", "fn main() {}\n");
    commit(&dir.join("other"));
    let on = "[dependencies]\npart = { path = \"../other/crates/part\" }\n[workspace]\n";
    dir.write("app/Cargo.toml", &package("app", on));
    dir.write("app/src/main.rs", "fn main() {}\n");
    // Also when that one has the user's home in it, and is not all given.
    for home in [None, Some("other")] {
        for sandbox in [false, true] {
            let run = giong_in(&dir.join("app"), &CHECK, sandbox);
            let run = match home {
                Some(home) => at_home(run, &dir.join(home)),
                None => run,
            };
            let v = run.run().report("check");
            assert_eq!(v["ok"], true, "{sandbox}, {home:?}: {v:#}");
            std::fs::remove_dir_all(dir.join("app/target")).unwrap();
        }
    }
}

/// `run` for a user with this home directory, and the machine's toolchains.
fn at_home(run: Run, home: &Path) -> Run {
    let mut run = run.env("HOME", home);
    for (name, at) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        let set = std::env::var_os(name).map(PathBuf::from);
        let users = || PathBuf::from(std::env::var_os("HOME").unwrap()).join(at);
        run = run.env(name, set.unwrap_or_else(users));
    }
    run
}

/// A path dependency is one crate of a repository: it builds from the files
/// beside its workspace as well, and is told its version, also as a submodule.
#[test]
fn a_part_of_another_repository_is_built_as_it_is_there() {
    let test = "a_part_of_another_repository_is_built_as_it_is_there";
    if !sandbox_here(test) || !git_here(test) {
        return;
    }
    let dir = TempDir::new("sandbox-part");
    dir.write("part/.gitignore", "target\nCargo.lock\n");
    dir.write("part/proto/a.proto", "message A {}\n");
    dir.write("part/rust/Cargo.toml", "[workspace]\nmembers = [\"lib\"]\n");
    dir.write("part/rust/lib/Cargo.toml", &package("part", ""));
    dir.write("part/rust/lib/src/lib.rs", "");
    dir.write(
        "part/rust/lib/build.rs",
        r#"use std::{env, fs, process::Command};
fn main() {
    let git = Command::new("git").args(["describe", "--always", "--dirty"]).output().unwrap();
    let mut said = String::from_utf8(git.stdout).unwrap();
    said += &fs::read_to_string("../../proto/a.proto").unwrap();
    fs::write(env::var("OUT_DIR").unwrap() + "/said.txt", said).unwrap();
}
"#,
    );
    commit(&dir.join("part"));
    let head = git(&dir.join("part"), &["rev-parse", "HEAD"]).unwrap();
    std::fs::create_dir(dir.join("super")).unwrap();
    let add = ["submodule", "add", "-q", "../part", "part"];
    git(&dir.join("super"), &["init", "-q"]).unwrap();
    let local = ["-c", "protocol.file.allow=always"];
    git(&dir.join("super"), &[&local[..], &add].concat()).unwrap();
    for at in ["../part", "../super/part"] {
        let on = format!("[dependencies]\npart = {{ path = \"{at}/rust/lib\" }}\n[workspace]\n");
        dir.write("app/Cargo.toml", &package("app", &on));
        dir.write("app/src/main.rs", "fn main() {}\n");
        for sandbox in [false, true] {
            let v = giong_in(&dir.join("app"), &CHECK, sandbox).run();
            let v = v.report("check");
            assert_eq!(v["ok"], true, "{sandbox}, {at}: {v:#}");
            let target = dir.join("app/target");
            let want = format!("{}\nmessage A {{}}\n", &head[..7]);
            assert_eq!(made(&target, "said.txt"), want, "{sandbox}, {at}");
            std::fs::remove_dir_all(target).unwrap();
        }
    }
}

/// A crate from git asks for its version with `--dirty`, for which git tries
/// to write its index again, and a crate among the downloaded ones asks and
/// goes on when there is no repository. Above that is the user's.
#[test]
fn a_crate_of_somebody_elses_asks_git_for_its_version() {
    let test = "a_crate_of_somebody_elses_asks_git_for_its_version";
    if !sandbox_here(test) || !git_here(test) {
        return;
    }
    let dir = TempDir::new("sandbox-describe");
    let script = r#"use std::{env, fs, process::Command};
fn main() {
    let git = Command::new("git").args(["describe", "--always", "--dirty"]).output().unwrap();
    let said = String::from_utf8_lossy(&git.stdout).into_owned();
    let out = env::var("OUT_DIR").unwrap();
    fs::write(format!("{out}/{}.txt", env::var("CARGO_PKG_NAME").unwrap()), said).unwrap();
}
"#;
    dir.write("theirs/Cargo.toml", &package("theirs", ""));
    dir.write("theirs/src/lib.rs", "");
    dir.write("theirs/build.rs", script);
    commit(&dir.join("theirs"));
    let vendored = "app/vendor/vendored";
    dir.write(&format!("{vendored}/Cargo.toml"), &package("vendored", ""));
    dir.write(&format!("{vendored}/src/lib.rs"), "");
    dir.write(&format!("{vendored}/build.rs"), script);
    let sum = format!("{vendored}/.cargo-checksum.json");
    dir.write(&sum, "{\"files\":{}}");
    dir.write(
        "app/.cargo/config.toml",
        "[source.crates-io]\nreplace-with = \"v\"\n[source.v]\ndirectory = \"vendor\"\n",
    );
    let theirs = dir.join("theirs").display().to_string();
    let on = format!(
        "[dependencies]\nvendored = \"0.1\"\ntheirs = {{ git = \"file://{theirs}\" }}\n\
         [workspace]\n"
    );
    dir.write("app/Cargo.toml", &package("app", &on));
    dir.write("app/src/main.rs", "fn main() {}\n");
    dir.write("app/.gitignore", "target\n");
    commit(&dir.join("app"));
    let head = git(&dir.join("theirs"), &["rev-parse", "HEAD"]).unwrap();
    for sandbox in [false, true] {
        let run = giong_in(&dir.join("app"), &CHECK, sandbox);
        let v = run
            .env("CARGO_HOME", dir.join("cargo"))
            .run()
            .report("check");
        assert_eq!(v["ok"], true, "{sandbox}: {v:#}");
        assert_eq!(refused(&v), [] as [&Value; 0], "{v:#}");
        let target = dir.join("app/target");
        let (from_git, vendored) = (made(&target, "theirs.txt"), made(&target, "vendored.txt"));
        assert_eq!(from_git.trim(), &head[..7], "{sandbox}");
        // Without the sandbox it is told the version of the user's project.
        assert_eq!(vendored.is_empty(), sandbox, "{vendored}");
        std::fs::remove_dir_all(target).unwrap();
    }
}

/// `.env.development` is in many a repository, and `.giong` in a project that
/// `giong dev` is used in: neither makes a version a changed one. What was
/// written into the first since is the user's own again.
#[test]
fn a_secret_that_git_keeps_is_no_change() {
    let test = "a_secret_that_git_keeps_is_no_change";
    if !sandbox_here(test) || !git_here(test) {
        return;
    }
    let dir = TempDir::new("sandbox-kept");
    dir.write("repo/web/.env.development", "API=http://localhost:3000\n");
    dir.write("repo/.gitignore", "target\nCargo.lock\n");
    dir.write("repo/rust/Cargo.toml", &package("app", "[workspace]\n"));
    dir.write("repo/rust/src/main.rs", "fn main() {}\n");
    dir.write(
        "repo/rust/build.rs",
        r#"use std::{env, fs, process::Command};
fn main() {
    let mut said = String::new();
    for ask in [&["describe", "--always", "--dirty"][..], &["status", "--porcelain"]] {
        let git = Command::new("git").args(ask).output().unwrap();
        said += &String::from_utf8(git.stdout).unwrap();
    }
    fs::write(env::var("OUT_DIR").unwrap() + "/said.txt", said).unwrap();
}
"#,
    );
    let repo = dir.join("repo");
    commit(&repo);
    let head = git(&repo, &["rev-parse", "HEAD"]).unwrap();
    let file = repo.join("web/.env.development");
    let builds = || {
        [false, true].map(|sandbox| {
            // git has to read it: it is not as old as it was.
            let text = std::fs::read(&file).unwrap();
            std::fs::write(&file, text).unwrap();
            let v = giong_in(&repo.join("rust"), &CHECK, sandbox).run();
            let v = v.report("check");
            assert_eq!(v["ok"], true, "{sandbox}: {v:#}");
            let target = repo.join("rust/target");
            let said = made(&target, "said.txt");
            std::fs::remove_dir_all(target).unwrap();
            said
        })
    };
    let said = builds();
    assert_eq!(said[0], format!("{}\n", &head[..7]));
    assert_eq!(said[1], said[0]);
    // Of another one it is not told what git may not read, and goes on.
    dir.write("repo/rust/.giong/dev.log", "a line\n");
    dir.write("repo/web/.env.development", "API=https://example.org\n");
    let said = builds();
    let want = format!("{}-dirty\n M web/.env.development\n", &head[..7]);
    assert_eq!(said[0], format!("{want}?? rust/.giong/\n"));
    assert!(said[1].starts_with(&want), "{said:?}");
    // Kept in two parts, of which git renews the larger one's time.
    let split = ["update-index", "--split-index"];
    git(&repo, &split).unwrap();
    assert!(builds()[1].starts_with(&want));
    // For the hook of a commit of all that changed git has another index, and
    // locks that one.
    dir.write("repo/rust/src/main.rs", "fn main() { }\n");
    let hook = format!("#!/bin/sh\ncd rust && exec '{GIONG}' check --no-clippy --sandbox >&2\n");
    let hook = dir.write("repo/.git/hooks/pre-commit", &hook);
    std::fs::set_permissions(hook, PermissionsExt::from_mode(0o755)).unwrap();
    for (i, args) in [
        &["commit", "-aqm", "all of it", "--no-gpg-sign"][..],
        &["commit", "-qm", "one", "--no-gpg-sign", "rust/src/main.rs"],
    ]
    .iter()
    .enumerate()
    {
        dir.write("repo/rust/src/main.rs", &format!("fn main() {{}} // {i}\n"));
        git(&repo, args).unwrap();
    }
}

/// A submodule has a list of its files of its own, and so has a repository that
/// was only put into the project.
#[test]
fn a_secret_that_git_keeps_in_a_part_is_no_change() {
    let test = "a_secret_that_git_keeps_in_a_part_is_no_change";
    if !sandbox_here(test) || !git_here(test) {
        return;
    }
    let dir = TempDir::new("sandbox-kept-part");
    dir.write("part/.gitignore", "Cargo.lock\n");
    dir.write("part/.env.test", "API=http://localhost:3000\n");
    dir.write("part/Cargo.toml", &package("part", ""));
    dir.write("part/src/lib.rs", "");
    dir.write(
        "part/build.rs",
        r#"use std::{env, fs, process::Command};
fn main() {
    let git = Command::new("git").args(["describe", "--always", "--dirty"]).output().unwrap();
    fs::write(env::var("OUT_DIR").unwrap() + "/said.txt", git.stdout).unwrap();
}
"#,
    );
    commit(&dir.join("part"));
    let head = git(&dir.join("part"), &["rev-parse", "HEAD"]).unwrap();
    let on = "[dependencies]\npart = { path = \"part\" }\n[workspace]\n";
    dir.write("super/Cargo.toml", &package("app", on));
    dir.write("super/src/main.rs", "fn main() {}\n");
    dir.write("super/.gitignore", "target\nCargo.lock\n");
    let whole = dir.join("super");
    git(&whole, &["init", "-q"]).unwrap();
    let local = ["-c", "protocol.file.allow=always"];
    let add = ["submodule", "add", "-q", "../part", "part"];
    git(&whole, &[&local[..], &add].concat()).unwrap();
    git(&whole, &["add", "-A"]).unwrap();
    git(&whole, &["commit", "-qm", "all", "--no-gpg-sign"]).unwrap();
    // git has to read it: it is not as old as it was.
    let file = whole.join("part/.env.test");
    let text = std::fs::read(&file).unwrap();
    std::fs::write(&file, text).unwrap();
    let v = giong_in(&whole, &CHECK, true).run().report("check");
    assert_eq!(v["ok"], true, "{v:#}");
    let said = made(&whole.join("target"), "said.txt");
    assert_eq!(said, format!("{}\n", &head[..7]));
}

/// cargo asks git about the files of a package whose build script does not say
/// what it goes by, and that reads the user's settings with all they name.
#[test]
fn the_users_settings_of_git_are_no_reason_to_fail() {
    let test = "the_users_settings_of_git_are_no_reason_to_fail";
    if !sandbox_here(test) || !git_here(test) {
        return;
    }
    let dir = TempDir::new("sandbox-gits");
    dir.write(
        "home/.gitconfig",
        "[core]\n\texcludesFile = ~/.gitignore_global\n[include]\n\tpath = more/work\n",
    );
    dir.write("home/.gitignore_global", "*.log\n");
    dir.write("home/more/work", "[user]\n\tname = x\n");
    std::fs::create_dir(dir.join("empty")).unwrap();
    dir.write("app/.gitignore", "target\nCargo.lock\n");
    dir.write("app/Cargo.toml", &package("app", "[workspace]\n"));
    dir.write("app/src/main.rs", "fn main() {}\n");
    dir.write("app/build.rs", "fn main() {}\n");
    commit(&dir.join("app"));
    // Without a setting for it, the list of what is no part of any repository
    // is beside the settings.
    dir.write("xdg/git/ignore", "*.log\n");
    for (home, xdg) in [("home", "none"), ("empty", "xdg")] {
        for sandbox in [false, true] {
            let run = giong_in(&dir.join("app"), &CHECK, sandbox);
            let run = at_home(run, &dir.join(home)).env("XDG_CONFIG_HOME", dir.join(xdg));
            let v = run.run().report("check");
            assert_eq!(v["ok"], true, "{sandbox}, {home}: {v:#}");
            std::fs::remove_dir_all(dir.join("app/target")).unwrap();
        }
    }
    // For a crate from a repository cargo opens its own copy, with a project
    // that is in none. What is included for that copy is not for the project.
    dir.write("dep/Cargo.toml", &package("dep", ""));
    dir.write("dep/src/lib.rs", "");
    commit(&dir.join("dep"));
    dir.write(
        "home/.gitconfig",
        "[user]\n\tname = x\n[includeIf \"gitdir:~/\"]\n\tpath = more/copies\n",
    );
    dir.write(
        "home/more/copies",
        "[core]\n\texcludesFile = ~/.gitignore_global\n",
    );
    let url = dir.join("dep").display().to_string();
    let on = format!("[dependencies]\ndep = {{ git = \"file://{url}\" }}\n[workspace]\n");
    dir.write("bare/Cargo.toml", &package("bare", &on));
    dir.write("bare/src/main.rs", "fn main() {}\n");
    // Outside the sandbox first, which downloads it.
    for sandbox in [false, true] {
        let run = giong_in(&dir.join("bare"), &CHECK, sandbox);
        let run = at_home(run, &dir.join("home")).env("CARGO_HOME", dir.join("home/.cargo"));
        let v = run.run().report("check");
        assert_eq!(v["ok"], true, "{sandbox}: {v:#}");
        std::fs::remove_dir_all(dir.join("bare/target")).unwrap();
    }
}

/// Compiled to count what of it runs, a program writes that down when it ends,
/// where it was started if nobody says otherwise: a build script in its source.
#[test]
fn a_build_that_measures_coverage_builds() {
    if !sandbox_here("a_build_that_measures_coverage_builds") {
        return;
    }
    let dir = TempDir::new("sandbox-coverage");
    let dep = "vendor/dep";
    dir.write(&format!("{dep}/Cargo.toml"), &package("dep", ""));
    dir.write(&format!("{dep}/src/lib.rs"), "");
    dir.write(&format!("{dep}/build.rs"), "fn main() {}\n");
    dir.write(&format!("{dep}/.cargo-checksum.json"), "{\"files\":{}}");
    dir.write(
        ".cargo/config.toml",
        "[source.crates-io]\nreplace-with = \"v\"\n[source.v]\ndirectory = \"vendor\"\n",
    );
    let on = "[workspace]\n[dependencies]\ndep = \"0.1\"\n";
    dir.write("Cargo.toml", &package("app", on));
    dir.write("src/lib.rs", "#[test]\nfn runs() {}\n");
    let v = giong_in(dir.path(), &["test", "--quick"], true)
        .env("RUSTFLAGS", "-Cinstrument-coverage")
        .env_remove("LLVM_PROFILE_FILE")
        .run()
        .report("test");
    assert_eq!(v["ok"], true, "{v:#}");
    let left = std::fs::read_dir(dir.join(dep)).unwrap().flatten();
    let left = left.filter(|e| e.path().extension().is_some_and(|x| x == "profraw"));
    assert_eq!(left.count(), 0);
}

/// A linker, a wrapper and a compiler that the project's files name, outside
/// the project, are tools of its build.
#[test]
fn the_tools_that_a_project_names_run() {
    if !sandbox_here("the_tools_that_a_project_names_run") {
        return;
    }
    let dir = TempDir::new("sandbox-tools");
    let ask = |args: &[&str]| {
        let out = Command::new("rustc").args(args).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let sysroot = ask(&["--print", "sysroot"]);
    let sysroot = Path::new(sysroot.trim());
    let about = ask(&["-vV"]);
    let host = about
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .unwrap();
    // As good as a toolchain that somebody built: `x.py` leaves such ones.
    for tool in ["cargo", "rustc", "rustdoc"] {
        let real = sysroot.join("bin").join(tool);
        let text = format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", real.display());
        program(&dir, &format!("own/bin/{tool}"), &text);
    }
    std::fs::create_dir_all(dir.join("own/lib/rustlib")).unwrap();
    program(&dir, "tools/cc", "#!/bin/sh\nexec cc \"$@\"\n");
    let wrap = "#!/bin/sh\nexec \"$@\" --cfg wrapped\n";
    program(&dir, "tools/wrap", wrap);
    let own = dir.join("own").display().to_string();
    dir.write(
        "app/rust-toolchain.toml",
        &format!("[toolchain]\npath = \"{own}\"\n"),
    );
    dir.write(
        "app/.cargo/config.toml",
        &format!(
            "[build]\nrustc-workspace-wrapper = \"../tools/wrap\"\n\
             [target.{host}]\nlinker = \"../tools/cc\"\n"
        ),
    );
    dir.write("app/Cargo.toml", &package("app", "[workspace]\n"));
    dir.write("app/build.rs", "fn main() {}\n");
    dir.write(
        "app/src/main.rs",
        "#[cfg(not(wrapped))]\ncompile_error!(\"not wrapped\");\nfn main() {}\n\
         #[test]\nfn runs() {}\n",
    );
    let builds = |env: &[(&str, &str)]| {
        for sandbox in [false, true] {
            let mut run = giong_in(&dir.join("app"), &["test", "--quick"], sandbox);
            for (name, value) in env {
                run = run.env(name, value);
            }
            let v = run.env_remove("RUSTUP_TOOLCHAIN").run().report("test");
            assert_eq!(v["ok"], true, "{sandbox}, {env:?}: {v:#}");
            std::fs::remove_dir_all(dir.join("app/target")).unwrap();
        }
    };
    builds(&[]);
    // And so are those that variables name, from where cargo is.
    std::fs::remove_file(dir.join("app/.cargo/config.toml")).unwrap();
    std::fs::remove_file(dir.join("app/rust-toolchain.toml")).unwrap();
    dir.write("app/rust-toolchain", &format!("{own}\n"));
    builds(&[
        ("RUSTC_WORKSPACE_WRAPPER", "../tools/wrap"),
        ("RUSTFLAGS", "-C linker=../tools/cc"),
    ]);
}

/// A program of the project's that is called as cargo calls build scripts, a
/// build script with a name of its own, one that hands an address on by a name
/// that looks like a secret, and an example that prints JSON.
#[test]
fn unusual_names_are_no_reason_to_fail() {
    if !sandbox_here("unusual_names_are_no_reason_to_fail") {
        return;
    }
    let dir = TempDir::new("sandbox-names");
    let build = "build = \"b\u{e2}tir.rs\"\n[workspace]\n";
    dir.write("Cargo.toml", &package("app", build));
    dir.write(
        "b\u{e2}tir.rs",
        "fn main() {\n    println!(\"cargo:rustc-env=AUTH_URL=https://example.org/login\");\n}\n",
    );
    dir.write(
        "src/lib.rs",
        "//! ```\n//! println!(\"{{\\\"reason\\\":\\\"none\\\"}}\");\n//! ```\n\
         pub const AT: &str = env!(\"AUTH_URL\");\n",
    );
    dir.write(
        "src/bin/build-script-server.rs",
        "fn main() {\n    println!(\"{}\", app::AT);\n}\n",
    );
    dir.write(
        "tests/server.rs",
        "#[test]\nfn it_serves() {\n    \
         let server = std::process::Command::new(env!(\"CARGO_BIN_EXE_build-script-server\"));\n    \
         let mut server = server;\n    let said = server.output().unwrap().stdout;\n    \
         assert_eq!(said, b\"https://example.org/login\\n\");\n}\n",
    );
    // In the sandbox from the start, and on what was compiled outside it.
    for (i, sandbox) in [true, false, true, true].into_iter().enumerate() {
        if i == 1 {
            std::fs::remove_dir_all(dir.join("target")).unwrap();
        }
        let v = giong_in(dir.path(), &["test", "--quick"], sandbox).run();
        let v = v.report("test");
        assert_eq!(v["ok"], true, "{sandbox}: {v:#}");
        assert_eq!(v["data"]["runs"][0]["passed"], 2, "{v:#}");
        // It is the program itself, and nothing that stands for it.
        let server = dir.join("target/debug/build-script-server");
        let program = std::fs::read(&server).unwrap();
        assert!(program.starts_with(b"\x7fELF"), "{sandbox}");
    }
}

/// A build script that finds no address, since its name looks like that of a
/// secret, takes the usual one: the same, as it happens, as the user's.
#[test]
fn a_variable_set_to_what_it_was_is_set() {
    if !sandbox_here("a_variable_set_to_what_it_was_is_set") {
        return;
    }
    let dir = TempDir::new("sandbox-same");
    dir.write("Cargo.toml", &package("app", "[workspace]\n"));
    dir.write(
        "build.rs",
        r#"fn main() {
    let at = std::env::var("AUTH_URL").unwrap_or("http://localhost:8080".into());
    println!("cargo::rustc-env=AUTH_URL=none");
    println!("cargo:rustc-env=AUTH_URL={at}");
}
"#,
    );
    let main = "pub const AT: &str = env!(\"AUTH_URL\");\nfn main() {}\n";
    dir.write("src/main.rs", main);
    let check = |url: &str| {
        let run = giong_in(dir.path(), &CHECK, true).env("AUTH_URL", url);
        let v = run.run().report("check");
        std::fs::remove_dir_all(dir.join("target")).unwrap();
        v
    };
    for url in ["http://localhost:8080", "https://example.org"] {
        let v = check(url);
        assert_eq!(v["ok"], true, "{url}: {v:#}");
    }
    // One that says of another directory that it is its own, with a word in
    // there about the user's, does not come to have that.
    dir.write(
        "build.rs",
        r#"use std::{env, fs};
fn main() {
    let made = env::var("OUT_DIR").unwrap() + "/made";
    for dir in ["out", "run"] {
        fs::create_dir_all(format!("{made}/{dir}")).unwrap();
    }
    for file in ["output", "run/stdout"] {
        fs::write(format!("{made}/{file}"), "cargo:rustc-env=AUTH_URL=guess\n").unwrap();
    }
    println!("cargo:rustc-env=OUT_DIR={made}/out");
}
"#,
    );
    let main = "const _: () = assert!(option_env!(\"AUTH_URL\").is_none());\n\
                const _: () = assert!(env!(\"OUT_DIR\").len() > 9);\nfn main() {}\n";
    dir.write("src/main.rs", main);
    for (url, ok) in [("https://example.org", true), ("guess", false)] {
        let v = check(url);
        assert_eq!(v["ok"], ok, "{url}: {v:#}");
    }
}

/// Where a message of the compiler's names a file that it wrote, that is there
/// to be looked at.
#[test]
fn a_file_that_the_compiler_names_is_there() {
    if !sandbox_here("a_file_that_the_compiler_names_is_there") {
        return;
    }
    let dir = TempDir::new("sandbox-long-type");
    dir.write("Cargo.toml", &package("app", "[workspace]\n"));
    let long = (0..60).fold("u8".to_string(), |t, _| format!("Option<Vec<{t}>>"));
    dir.write(
        "src/main.rs",
        &format!(
            "fn shown<T: std::fmt::Display>(_: T) {{}}\n\
             fn main() {{\n    let x: {long} = None;\n    shown(x);\n}}\n"
        ),
    );
    for sandbox in [false, true] {
        let v = giong_in(dir.path(), &CHECK, sandbox).run().report("check");
        assert_eq!(v["ok"], false, "{v:#}");
        assert_eq!(refused(&v), [] as [&Value; 0], "{v:#}");
        let said = v.to_string();
        let end = said.find(".txt");
        let Some(end) = end.filter(|_| said.contains("long-type")) else {
            eprintln!("SKIP: this compiler writes no long type to a file");
            return;
        };
        let begin = said[..end].rfind('\'').unwrap() + 1;
        let file = Path::new(&said[begin..end + 4]);
        assert!(file.is_file(), "{sandbox}: {file:?} {v:#}");
        assert!(file.starts_with(dir.join("target")), "{file:?}");
    }
}

/// rustdoc compiles and runs the examples of the documentation. When one does
/// what a build may not, that is not told of the compiler.
#[test]
fn an_example_that_writes_into_the_project_is_named() {
    if !sandbox_here("an_example_that_writes_into_the_project_is_named") {
        return;
    }
    let dir = TempDir::new("sandbox-example");
    dir.write("Cargo.toml", &package("app", "[workspace]\n"));
    dir.write(
        "src/lib.rs",
        "//! ```\n//! std::fs::write(\"made.txt\", \"x\").unwrap();\n//! ```\n",
    );
    let v = giong_in(dir.path(), &["test", "--quick"], true).run();
    let v = v.report("test");
    assert_eq!(v["ok"], false, "{v:#}");
    let said = refused(&v)[0];
    let title = said["title"].as_str().unwrap();
    let start = "an example in the documentation of app 0.1.0, or a macro that it uses, failed";
    assert!(title.starts_with(start), "{v:#}");
    assert!(
        said["fix"]
            .as_str()
            .unwrap()
            .starts_with("this crate is your own"),
        "{v:#}"
    );
    assert!(!dir.join("made.txt").exists());
}

/// A container has the project, the user's home, cargo's and rustup's below one
/// directory that every crate may read, `/usr` or `/opt` say. The programs in
/// it run, and what is the user's stays closed.
#[test]
fn a_home_below_what_every_crate_reads_stays_closed() {
    if !sandbox_here("a_home_below_what_every_crate_reads_stays_closed") {
        return;
    }
    let dir = TempDir::new("sandbox-below");
    // As good as `/opt`: what rustup has is open to every crate.
    dir.write("opt/settings.toml", "");
    let tool = program(&dir, "opt/tools/bin/tool", "#!/bin/sh\necho it runs\n");
    dir.write("opt/u/.ssh/id_ed25519", "made-up\n");
    dir.write("opt/u/app/.env", "PASSWORD=made-up\n");
    dir.write("opt/cargo/credentials.toml", "made-up\n");
    dir.write(
        "opt/u/app/Cargo.toml",
        &package("app", "[workspace]\n[dependencies]\ndep = \"0.1\"\n"),
    );
    dir.write("opt/u/app/src/main.rs", "fn main() {}\n");
    dir.write(
        "opt/u/app/.cargo/config.toml",
        "[source.crates-io]\nreplace-with = \"v\"\n[source.v]\ndirectory = \"vendor\"\n",
    );
    let dep = "opt/u/app/vendor/dep";
    dir.write(&format!("{dep}/Cargo.toml"), &package("dep", ""));
    dir.write(&format!("{dep}/src/lib.rs"), "");
    dir.write(&format!("{dep}/.cargo-checksum.json"), "{\"files\":{}}");
    dir.write(
        &format!("{dep}/build.rs"),
        &r#"use std::{env, fs, process::Command};
fn main() {
    let ran = Command::new("@/opt/tools/bin/tool").output().unwrap().stdout;
    let mut said = String::from_utf8(ran).unwrap();
    for file in ["u/.ssh/id_ed25519", "u/app/.env", "u/app/src/main.rs", "cargo/credentials.toml"] {
        let read = fs::read(format!("@/opt/{file}"));
        said += &format!("{file} {:?}\n", read.map(drop).map_err(|e| e.kind()));
    }
    for list in ["u", ""] {
        let read = fs::read_dir(format!("@/opt/{list}"));
        said += &format!("{list}/ {:?}\n", read.map(drop).map_err(|e| e.kind()));
    }
    fs::write(env::var("OUT_DIR").unwrap() + "/said.txt", said).unwrap();
}
"#
        .replace('@', dir.path().to_str().unwrap()),
    );
    // The toolchain itself, by its own path and not by rustup's.
    let sysroot = Command::new("rustc").args(["--print", "sysroot"]).output();
    let sysroot = String::from_utf8(sysroot.unwrap().stdout).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let mut path: Vec<PathBuf> = std::env::split_paths(&path).collect();
    path.insert(0, Path::new(sysroot.trim()).join("bin"));
    let path = std::env::join_paths(path).unwrap();
    assert!(tool.is_file());
    let said = [false, true].map(|sandbox| {
        let run = giong_in(&dir.join("opt/u/app"), &CHECK, sandbox)
            .env("HOME", dir.join("opt/u"))
            .env("CARGO_HOME", dir.join("opt/cargo"))
            .env("RUSTUP_HOME", dir.join("opt"))
            .env("PATH", &path);
        let v = run.run().report("check");
        assert_eq!(refused(&v).len(), usize::from(sandbox), "{v:#}");
        let target = dir.join("opt/u/app/target");
        let said = made(&target, "said.txt");
        std::fs::remove_dir_all(target).unwrap();
        said
    });
    assert_eq!(said[0].matches(" Ok(())\n").count(), 6, "{}", said[0]);
    let shut = " Err(PermissionDenied)\n";
    assert_eq!(said[1].matches(shut).count(), 6, "{}", said[1]);
    assert!(said.iter().all(|s| s.starts_with("it runs\n")), "{said:?}");
}
