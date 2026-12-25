//! `giong check`: compiler, clippy and giong's own source checks in one
//! report. The edits it offers are applied by `giong fix` and by agents
//! directly, so a byte offset that is off by one corrupts someone's code:
//! the tests here apply them and build again.

use std::path::Path;

use giong_json::Value;

use crate::harness::*;

const SOURCE: &str = r#"use std::cell::RefCell;
use std::time::Duration;

async fn tick() {}

async fn blocking() -> String {
    std::thread::sleep(Duration::from_millis(1));
    std::fs::read_to_string("x").unwrap_or_default()
}

fn fine_sync() {
    // std::thread::sleep(Duration::from_millis(1)) in a comment
    let _s = "std::thread::sleep in a string";
    std::thread::sleep(Duration::from_millis(1));
}

async fn borrow(c: &RefCell<u32>) {
    let g = c.borrow_mut();
    tick().await;
    drop(g);
}

async fn bind() {
    let _ = std::net::TcpListener::bind("localhost:8080");
}

fn main() {
    let v = vec![1, 2, 3];
    let _n = v.iter().count();
    fine_sync();
    let _ = (blocking(), borrow(&RefCell::new(0)), bind());
}
"#;

fn project(tag: &str, main: &str) -> TempDir {
    let dir = TempDir::new(tag);
    new_package(&dir, "chk", "");
    std::fs::write(dir.join("src/main.rs"), main).unwrap();
    dir
}

fn check(dir: &Path, extra: &[&str]) -> (Out, Value) {
    let mut run = giong(["check", "--json"]);
    for a in extra {
        run = run.arg(*a);
    }
    let out = run
        .dir(dir)
        .env("CARGO_TERM_COLOR", "never")
        .timeout(std::time::Duration::from_secs(300))
        .run();
    let v = out.report("check");
    (out, v)
}

fn findings(v: &Value) -> &Vec<Value> {
    v["findings"].as_array().unwrap()
}

fn lines_of(v: &Value, code: &str) -> Vec<u64> {
    let mut l: Vec<u64> = findings(v)
        .iter()
        .filter(|f| f["code"] == code)
        .map(|f| f["line"].as_u64().expect("a check finding has a line"))
        .collect();
    l.sort();
    l
}

#[test]
fn giongs_checks_find_what_blocks_a_worker_and_nothing_in_comments_or_sync_code() {
    if !crate::harness::toolchain(
        "giongs_checks_find_what_blocks_a_worker_and_nothing_in_comments_or_sync_code",
    ) {
        return;
    }
    if !has_command("check") {
        return;
    }
    let dir = project("check-giong", SOURCE);
    let (out, v) = check(dir.path(), &["--no-clippy"]);
    // Line 7 sleep and line 8 std::fs, in the async fn; not 12-14.
    assert_eq!(lines_of(&v, "GIONG-E5006"), vec![7, 8], "{}", out.dump());
    assert_eq!(lines_of(&v, "GIONG-E5008"), vec![18], "{}", out.dump());
    assert_eq!(lines_of(&v, "GIONG-E5007"), vec![24], "{}", out.dump());
    // "/" on every system, Windows too, for giong's checks and rustc's.
    for f in findings(&v) {
        assert_eq!(f["file"], "src/main.rs", "{f:#}");
    }
}

/// Every edit, applied to the file, replaces exactly the text it names, and
/// the project still builds with the edits of each finding applied.
#[test]
fn edits_replace_the_right_bytes_and_the_result_builds() {
    if !crate::harness::toolchain("edits_replace_the_right_bytes_and_the_result_builds") {
        return;
    }
    if !has_command("check") {
        return;
    }
    // Multi-byte text and CRLF line ends before the edits: offsets are bytes
    // of the file as it is on disk.
    let crlf = format!("// Gióng “quotes” é ё\n{SOURCE}").replace('\n', "\r\n");
    for (tag, text) in [
        ("check-edits-lf", SOURCE.to_string()),
        ("check-edits-crlf", crlf),
    ] {
        let dir = project(tag, &text);
        let (out, v) = check(dir.path(), &[]);
        let bytes = std::fs::read(dir.join("src/main.rs")).unwrap();
        let fixable: Vec<&Value> = findings(&v)
            .iter()
            .filter(|f| f["fixable"] == true)
            .collect();
        assert!(
            fixable.iter().any(|f| f["code"] == "GIONG-E5007"),
            "{tag}: the host-name bind has no edit\n{}",
            out.dump()
        );
        for f in &fixable {
            for e in f["edits"].as_array().unwrap() {
                let (s, en) = (
                    e["start_byte"].as_u64().unwrap() as usize,
                    e["end_byte"].as_u64().unwrap() as usize,
                );
                assert!(en <= bytes.len(), "{tag}: edit past the end: {f:#}");
                let old = std::str::from_utf8(&bytes[s..en])
                    .unwrap_or_else(|_| panic!("{tag}: edit splits a character: {f:#}"));
                assert!(
                    !old.contains('\r'),
                    "{tag}: an edit swallows a line end: {f:#}"
                );
                if f["code"] == "GIONG-E5007" {
                    assert_eq!(old, "localhost", "{tag}: {f:#}");
                }
            }
            // This finding's edits alone, applied from the end.
            let mut edits: Vec<&Value> = f["edits"].as_array().unwrap().iter().collect();
            edits.sort_by_key(|e| std::cmp::Reverse(e["start_byte"].as_u64().unwrap()));
            let mut fixed = bytes.clone();
            for e in edits {
                let (s, en) = (
                    e["start_byte"].as_u64().unwrap() as usize,
                    e["end_byte"].as_u64().unwrap() as usize,
                );
                fixed.splice(s..en, e["replacement"].as_str().unwrap().bytes());
            }
            std::fs::write(dir.join("src/main.rs"), &fixed).unwrap();
            let build =
                std::process::Command::new(std::env::var_os("CARGO").unwrap_or("cargo".into()))
                    .args(["check", "--offline", "--quiet"])
                    .current_dir(dir.path())
                    .env_remove("CARGO_TARGET_DIR")
                    .env_remove("RUSTFLAGS")
                    .output()
                    .unwrap();
            assert!(
                build.status.success(),
                "{tag}: {} applied breaks the build:\n{}",
                f["title"],
                String::from_utf8_lossy(&build.stderr)
            );
            std::fs::write(dir.join("src/main.rs"), &bytes).unwrap();
        }
    }
}

#[test]
fn a_compile_error_is_an_error_at_its_place() {
    if !crate::harness::toolchain("a_compile_error_is_an_error_at_its_place") {
        return;
    }
    if !has_command("check") {
        return;
    }
    let dir = project("check-broken", "fn main() {\n    let x: u32 = \"no\";\n}\n");
    let (out, v) = check(dir.path(), &[]);
    out.expect_code(1);
    let e = findings(&v)
        .iter()
        .find(|f| f["code"] == "GIONG-E5009")
        .unwrap_or_else(|| panic!("no E5009\n{}", out.dump()));
    assert_eq!(e["severity"], "error");
    assert_eq!(e["file"], "src/main.rs", "{e:#}");
    assert_eq!(e["line"], 2);
}

#[test]
fn a_clean_project_is_ok() {
    if !crate::harness::toolchain("a_clean_project_is_ok") {
        return;
    }
    if !has_command("check") {
        return;
    }
    let dir = project("check-clean", "fn main() {\n    println!(\"hello\");\n}\n");
    let (out, v) = check(dir.path(), &[]);
    out.expect_code(0);
    assert!(findings(&v).is_empty(), "{}", out.dump());
}

/// One problem, one finding: clippy's `await_holding_refcell_ref` and
/// giong's E5008 describe the same borrow.
#[test]
fn one_problem_is_reported_once() {
    if !crate::harness::toolchain("one_problem_is_reported_once") {
        return;
    }
    if !has_command("check") {
        return;
    }
    let dir = project("check-dup", SOURCE);
    let (out, v) = check(dir.path(), &[]);
    let at_18: Vec<&Value> = findings(&v).iter().filter(|f| f["line"] == 18).collect();
    assert_eq!(at_18.len(), 1, "{at_18:#?}\n{}", out.dump());
}

/// A file in the middle of an edit (unbalanced braces, half a statement) is
/// what `giong check` meets most often while someone types: it reports what
/// the compiler says and never panics. Found by the `lint` fuzz target.
#[test]
fn a_half_typed_file_does_not_panic() {
    if !crate::harness::toolchain("a_half_typed_file_does_not_panic") {
        return;
    }
    if !has_command("check") {
        return;
    }
    let dir = project(
        "check-half-typed",
        "u:D;\n\nasync frig {\n g{\n let _n = vln((Durat8`)dy\n}\n\nac.borrow_mut();OG\n/",
    );
    let (out, v) = check(dir.path(), &["--no-clippy"]);
    assert!(!out.stderr.contains("panicked"), "{}", out.dump());
    assert_eq!(v["ok"], false, "{}", out.dump());
}

/// The first step of the CI that `giong new` writes is `cargo fmt --check`,
/// and `giong check` said "No problems found" for code it refuses. One
/// warning for the project, whatever the number of files, and only while
/// `cargo fmt` would change something.
#[test]
fn code_that_cargo_fmt_refuses_is_one_warning_for_the_project() {
    let test = "code_that_cargo_fmt_refuses_is_one_warning_for_the_project";
    if !crate::harness::toolchain(test) || !has_rustfmt(test) {
        return;
    }
    let dir = project(
        "check-fmt",
        "mod a;\nmod b;\nfn main() { a::a( ); b::b( ) }\n",
    );
    dir.write("src/a.rs", "pub fn a() {  }\n");
    dir.write("src/b.rs", "pub fn b() {  }\n");
    let (out, v) = check(dir.path(), &[]);
    out.expect_code(0);
    let found: Vec<&Value> = findings(&v)
        .iter()
        .filter(|f| f["code"] == "GIONG-E5078")
        .collect();
    assert_eq!(found.len(), 1, "{}", out.dump());
    assert_eq!(found[0]["severity"], "warning");
    let detail = found[0]["detail"].as_str().unwrap();
    assert_eq!(detail, "src/a.rs, src/b.rs, src/main.rs", "{found:#?}");
    assert_eq!(
        v["data"]["unformatted"],
        giong_json::json!(["src/a.rs", "src/b.rs", "src/main.rs"])
    );

    // A project that rustfmt is told to leave alone is not meant to be
    // formatted.
    dir.write("rustfmt.toml", "disable_all_formatting = true\n");
    let (out, v) = check(dir.path(), &[]);
    assert!(findings(&v).is_empty(), "{}", out.dump());
    std::fs::remove_file(dir.join("rustfmt.toml")).unwrap();

    let fmt = std::process::Command::new("cargo")
        .arg("fmt")
        .current_dir(dir.path())
        .status()
        .unwrap();
    assert!(fmt.success());
    let (out, v) = check(dir.path(), &[]);
    assert!(findings(&v).is_empty(), "{}", out.dump());
    assert_eq!(v["data"]["unformatted"], giong_json::json!([]));
}

/// `giong check` has cargo look at the whole workspace, whatever package the
/// arguments name, and the formatting is looked at in the same packages: it
/// said "No problems found" beside a file that the CI refuses. An `--exclude`
/// that matches nothing leaves nothing out, as cargo takes it.
#[test]
fn the_formatting_is_checked_in_the_packages_that_cargo_checks() {
    let test = "the_formatting_is_checked_in_the_packages_that_cargo_checks";
    if !crate::harness::toolchain(test) || !has_rustfmt(test) {
        return;
    }
    let dir = TempDir::new("check-fmt-chosen");
    dir.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"api\", \"legacy\"]\nresolver = \"2\"\n",
    );
    for (name, source) in [("api", "pub fn a() {}\n"), ("legacy", "pub fn l() {  }\n")] {
        dir.write(
            &format!("{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        );
        dir.write(&format!("{name}/src/lib.rs"), source);
    }
    let legacy = giong_json::json!(["legacy/src/lib.rs"]);
    for (args, unformatted) in [
        (&["--", "--manifest-path", "api/Cargo.toml"][..], &legacy),
        (&["--", "-p", "api"], &legacy),
        (&["--", "--exclude", "gone"], &legacy),
        (&["--", "--exclude", "legacy"], &giong_json::json!([])),
    ] {
        let (out, v) = check(dir.path(), args);
        out.expect_code(0);
        assert_eq!(&v["data"]["unformatted"], unformatted, "{args:?}: {v:#}");
    }
}

/// Without rustfmt there is nothing to compare with, and nothing to say.
#[test]
fn without_rustfmt_nothing_is_said_about_the_formatting() {
    let test = "without_rustfmt_nothing_is_said_about_the_formatting";
    if !crate::harness::toolchain(test) {
        return;
    }
    let dir = project("check-no-fmt", "fn main() {  }\n");
    let tools = TempDir::new("check-no-fmt-tools");
    // What rustup's cargo answers when the component is not installed.
    let cargo = fake_tool(
        tools.path(),
        "cargo",
        "if [ \"$1\" = fmt ]; then echo \"error: 'cargo-fmt' is not installed\" >&2; exit 1; fi\n\
         exec cargo \"$@\"",
        "if \"%1\"==\"fmt\" (echo error: 'cargo-fmt' is not installed 1>&2 & exit /b 1)\r\n\
         cargo.exe %*",
    );
    let out = giong(["check", "--json"])
        .dir(dir.path())
        .env("CARGO", cargo)
        .timeout(std::time::Duration::from_secs(300))
        .run();
    let v = out.report("check");
    out.expect_code(0);
    assert!(findings(&v).is_empty(), "{}", out.dump());
    assert!(v["data"]["unformatted"].is_null(), "{}", out.dump());
}

/// Whether clippy is installed is asked only when `cargo clippy` failed
/// before the compiler said anything: with clippy a check starts cargo for
/// nothing but the check itself, and without it `cargo check` runs instead.
#[test]
fn clippy_is_asked_for_only_when_it_did_not_run() {
    if !crate::harness::toolchain("clippy_is_asked_for_only_when_it_did_not_run") {
        return;
    }
    let dir = project("check-clippy", "fn main() {}\n");
    let tools = TempDir::new("check-clippy-tools");
    // `cargo clippy` stands for an installed clippy by running `cargo check`,
    // so the test needs none. `MISSING` has it answer as rustup's cargo does
    // without the component.
    let cargo = fake_tool(
        tools.path(),
        "cargo",
        "echo \"$*\" >> \"$CALLS\"\n\
         [ \"$1\" = clippy ] || exec cargo \"$@\"\n\
         if [ -n \"$MISSING\" ]; then echo \"error: 'cargo-clippy' is not installed\" >&2; exit 1; fi\n\
         shift; exec cargo check \"$@\"",
        "echo %* >> \"%CALLS%\"\r\n\
         if not \"%1\"==\"clippy\" goto real\r\n\
         if not \"%MISSING%\"==\"\" (echo error: 'cargo-clippy' is not installed 1>&2 & exit /b 1)\r\n\
         cargo.exe check --message-format=json --workspace --all-targets\r\n\
         exit /b %ERRORLEVEL%\r\n\
         :real\r\n\
         cargo.exe %*",
    );
    let run = |missing: &str| {
        let calls = tools.join(format!("calls{missing}"));
        let out = giong(["check", "--json"])
            .dir(dir.path())
            .env("CARGO", &cargo)
            .env("CALLS", &calls)
            .env("MISSING", missing)
            .timeout(std::time::Duration::from_secs(300))
            .run();
        out.expect_code(0);
        let v = out.report("check");
        assert!(findings(&v).is_empty(), "{}", out.dump());
        let calls = std::fs::read_to_string(calls).unwrap();
        (v["data"]["tool"].as_str().unwrap_or("").to_string(), calls)
    };
    let (tool, calls) = run("");
    assert_eq!(tool, "cargo clippy", "{calls}");
    assert!(!calls.contains("--version"), "{calls}");
    let (tool, calls) = run("yes");
    assert_eq!(tool, "cargo check", "{calls}");
    assert!(calls.lines().any(|c| c.starts_with("check ")), "{calls}");
}

/// The guide and the page of GIONG-E5004 say that `giong check` reports the
/// crates that need Tokio, and only `giong doctor` did: a service with
/// reqwest passed the check and panicked at its first request.
#[test]
fn a_crate_that_needs_tokio_is_reported_where_it_is_written() {
    if !crate::harness::toolchain("a_crate_that_needs_tokio_is_reported_where_it_is_written") {
        return;
    }
    // A crate of the same name from a directory, so the test runs offline.
    let dir = TempDir::new("check-tokio");
    new_package(
        &dir,
        "chk",
        "\n[dependencies]\nreqwest = { path = \"reqwest\" }\n",
    );
    dir.write(
        "reqwest/Cargo.toml",
        "[package]\nname = \"reqwest\"\nversion = \"0.12.0\"\nedition = \"2021\"\n",
    );
    dir.write("reqwest/src/lib.rs", "");
    let (out, v) = check(dir.path(), &["--no-clippy"]);
    let found: Vec<&Value> = findings(&v)
        .iter()
        .filter(|f| f["code"] == "GIONG-E5004")
        .collect();
    assert_eq!(found.len(), 1, "{}", out.dump());
    assert_eq!(found[0]["severity"], "warning");
    assert_eq!(found[0]["file"], "Cargo.toml");
    let line = found[0]["line"].as_u64().unwrap() as usize;
    let text = dir.read("Cargo.toml");
    let at = text.lines().nth(line - 1).unwrap();
    assert!(at.starts_with("reqwest = "), "line {line}: {at}");
    // The same finding as doctor's, word for word.
    let doctor = giong(["doctor", "--json"]).dir(dir.path()).run();
    let d = doctor.report("doctor");
    assert!(findings(&d).contains(found[0]), "{}", doctor.dump());
}
