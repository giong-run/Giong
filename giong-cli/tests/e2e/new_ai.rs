//! `giong new`, `giong ai init`, `giong fix` and `giong test`, run as an
//! agent runs them. Each test returns early (with a note) while its command
//! is not registered in this build.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use giong_json::{json, Value};

use crate::harness::{
    giong, grep_files, has_command, has_rustfmt, new_package, toolchain, TempDir,
};

pub fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

pub fn cargo() -> Command {
    let mut c = Command::new(std::env::var_os("CARGO").unwrap_or("cargo".into()));
    c.env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTFLAGS")
        // CI sets CARGO_TERM_COLOR=always; these tests read cargo's words.
        .env("CARGO_TERM_COLOR", "never");
    c
}

fn cargo_reads(dir: &Path) -> Result<(), String> {
    let out = cargo()
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .current_dir(dir)
        .output()
        .unwrap();
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

/// Every file under `dir` with its bytes, for before/after comparisons.
pub fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if e.file_name() == "target" || e.file_name() == ".git" {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((
                    p.strip_prefix(dir).unwrap().to_path_buf(),
                    std::fs::read(&p).unwrap(),
                ));
            }
        }
    }
    out.sort();
    out
}

fn codes(v: &Value) -> Vec<String> {
    v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["code"].as_str().unwrap().to_string())
        .collect()
}

pub fn new_local(dir: &Path, path: &str, extra: &[&str]) -> crate::harness::Out {
    let mut run = giong(["new", path, "--no-git", "--json", "--giong-path"])
        .arg(workspace())
        .dir(dir)
        .timeout(Duration::from_secs(120));
    for e in extra {
        run = run.arg(e);
    }
    run.run()
}

#[test]
fn new_dry_run_writes_nothing() {
    if !has_command("new") {
        return;
    }
    let dir = TempDir::new("new-dry");
    let before = snapshot(dir.path());
    let out = giong(["new", "app", "--dry-run", "--json"])
        .dir(dir.path())
        .run();
    out.report("new");
    out.expect_code(0);
    assert_eq!(snapshot(dir.path()), before, "--dry-run wrote files");
    assert!(!dir.join("app").exists());
}

/// Every template and store combination writes a project cargo reads, and
/// the project passes its own `giong doctor` (fast dev profile, no Tokio).
#[test]
fn every_template_writes_a_project_cargo_reads_and_doctor_accepts() {
    // It reads the project with cargo.
    if !has_command("new")
        || !toolchain("every_template_writes_a_project_cargo_reads_and_doctor_accepts")
    {
        return;
    }
    let combos: &[&[&str]] = &[
        &["--template", "web"],
        &["--template", "web", "--tls"],
        &["--template", "web", "--db", "postgres,redis"],
        &["--template", "web", "--db", "mysql"],
        &["--template", "grpc"],
        &["--template", "worker", "--db", "redis"],
        &["--template", "worker", "--db", "postgres"],
    ];
    for combo in combos {
        let dir = TempDir::new("new-combo");
        let out = new_local(dir.path(), "svc", combo);
        out.report("new");
        out.expect_code(0);
        let p = dir.join("svc");
        if let Err(e) = cargo_reads(&p) {
            panic!("giong new {combo:?}: cargo cannot read the project:\n{e}");
        }
        for f in ["Cargo.toml", ".gitignore", ".env.example", "AGENTS.md"] {
            assert!(p.join(f).exists(), "giong new {combo:?} wrote no {f}");
        }
        let gi = std::fs::read_to_string(p.join(".gitignore")).unwrap();
        assert!(
            gi.lines()
                .any(|l| l.trim() == ".env" || l.trim() == "/.env"),
            "giong new {combo:?}: .env is not in .gitignore"
        );
        if p.join(".mcp.json").exists() {
            let mcp = std::fs::read_to_string(p.join(".mcp.json")).unwrap();
            assert!(
                giong_json::parse(&mcp).is_ok(),
                "giong new {combo:?}: .mcp.json is not JSON"
            );
            assert!(
                !mcp.contains("GIONG_MCP_TOKEN=") && !mcp.to_lowercase().contains("bearer "),
                "giong new {combo:?}: a token is written into the committed .mcp.json"
            );
        }
        let v = giong(["doctor", "--json"])
            .dir(&p)
            .timeout(Duration::from_secs(120))
            .run()
            .report("doctor");
        let c = codes(&v);
        assert!(
            !c.contains(&"GIONG-E5012".into()) && !c.contains(&"GIONG-E5004".into()),
            "giong new {combo:?}: the project fails its own doctor: {v:#}"
        );
    }
}

/// The imports of a template are in order for one name and not for the
/// next, and so are its line breaks: a new project must pass the format step
/// of its own CI under every name.
#[test]
fn a_new_project_is_formatted_whatever_its_name() {
    let test = "a_new_project_is_formatted_whatever_its_name";
    let rustfmt = Command::new("rustfmt").arg("--version").output();
    if !has_command("new") || !toolchain(test) || !rustfmt.is_ok_and(|o| o.status.success()) {
        return;
    }
    let combos: &[&[&str]] = &[
        &["--template", "web"],
        &["--template", "web", "--db", "postgres,redis", "--tls"],
        &["--template", "web", "--db", "mysql"],
        &["--template", "web", "--db", "none", "--tls"],
        &["--template", "grpc", "--tls"],
        &["--template", "worker", "--db", "none"],
        &["--template", "worker", "--db", "redis"],
        &["--template", "worker", "--db", "postgres"],
        &["--template", "worker", "--db", "mysql"],
    ];
    let mut unformatted = Vec::new();
    for combo in combos {
        // Sorts before `giong`, after it, and long enough to break lines.
        for name in ["api", "zoo", "warehouse_inventory_service"] {
            let dir = TempDir::new("new-fmt");
            let out = new_local(dir.path(), name, combo);
            out.expect_code(0);
            let check = cargo()
                .args(["fmt", "--check"])
                .current_dir(dir.join(name))
                .output()
                .unwrap();
            if !check.status.success() {
                let diff = String::from_utf8_lossy(&check.stdout).into_owned();
                unformatted.push(format!("{name} {combo:?}:\n{diff}"));
            }
        }
    }
    assert!(unformatted.is_empty(), "{}", unformatted.join("\n"));
}

/// A copy of a project (`cp -r`, with its `target/`) runs the build script
/// that was compiled in the first one: it must embed the copy's migrations.
/// And what it writes may name no path, or a project that moved does not
/// build.
#[test]
fn a_copied_or_moved_project_embeds_its_own_migrations() {
    if !has_command("new") || !toolchain("a_copied_or_moved_project_embeds_its_own_migrations") {
        return;
    }
    let dir = TempDir::new("new-copy");
    new_local(dir.path(), "first", &[]).expect_code(0);
    new_local(dir.path(), "copy", &[]).expect_code(0);
    let (first, copy) = (dir.join("first"), dir.join("copy"));
    std::fs::write(
        copy.join("migrations/0002_only_here.sql"),
        "-- \"quoted\" \\ é\nCREATE TABLE only_here (id INTEGER);\n",
    )
    .unwrap();
    let script = dir.join(format!("script{}", std::env::consts::EXE_SUFFIX));
    let built = Command::new(std::env::var_os("RUSTC").unwrap_or("rustc".into()))
        .args(["--edition", "2021", "build.rs", "-o"])
        .arg(&script)
        .current_dir(&first)
        .env("CARGO_MANIFEST_DIR", &first)
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");
    let ran = Command::new(&script)
        .current_dir(&copy)
        .env("CARGO_MANIFEST_DIR", &copy)
        .env("OUT_DIR", dir.path())
        .output()
        .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    let list = dir.read("migrations.rs");
    assert!(list.contains("0001_init.sql"), "{list}");
    assert!(list.contains("CREATE TABLE only_here"), "{list}");
    let place = dir.path().display().to_string();
    assert!(!list.contains(&place), "a path of the project:\n{list}");
    assert!(!list.contains("include_str!"), "{list}");
}

/// Whatever name is asked for, `giong new` either refuses it with a code and
/// writes nothing, or writes a project cargo reads. Never half a project.
#[test]
fn odd_names_are_refused_or_give_a_valid_package() {
    // It reads the project with cargo.
    if !has_command("new") || !toolchain("odd_names_are_refused_or_give_a_valid_package") {
        return;
    }
    for name in [
        "a b",
        "self",
        "test",
        "core",
        "std",
        "Café",
        "x-y_z",
        "9lives",
        "-dash",
        "a\"b",
        "{{name}}",
        "con",
        "very-long-name-very-long-name-very-long-name-very-long-name-xx",
    ] {
        let dir = TempDir::new("new-name");
        let before = snapshot(dir.path());
        let out = new_local(dir.path(), "proj", &["--name", name]);
        let v = out.report("new");
        if v.get("error").is_some() {
            assert_eq!(
                snapshot(dir.path()),
                before,
                "--name {name:?} failed but wrote files"
            );
            continue;
        }
        if let Err(e) = cargo_reads(&dir.join("proj")) {
            panic!("--name {name:?} was accepted but cargo cannot read the project:\n{e}");
        }
    }
}

#[test]
fn new_never_writes_over_a_directory_with_files() {
    if !has_command("new") {
        return;
    }
    let dir = TempDir::new("new-existing");
    dir.write("app/notes.txt", "mine");
    dir.write("app/Cargo.toml", "[package]\nname = \"mine\"\n");
    let before = snapshot(dir.path());
    let out = new_local(dir.path(), "app", &[]);
    let v = out.report("new");
    assert!(
        v.get("error").is_some(),
        "giong new wrote into a directory with files: {v:#}"
    );
    assert_eq!(snapshot(dir.path()), before);
    // A file with the project's name.
    let dir = TempDir::new("new-file");
    dir.write("app", "a file");
    let v = new_local(dir.path(), "app", &[]).report("new");
    assert!(v.get("error").is_some(), "{v:#}");
    assert_eq!(dir.read("app"), "a file");
    // An empty directory is fine.
    let dir = TempDir::new("new-empty");
    std::fs::create_dir_all(dir.join("app")).unwrap();
    new_local(dir.path(), "app", &[]).expect_code(0);
    assert!(dir.join("app/Cargo.toml").exists());
}

/// `giong ai init` twice changes nothing the second time, keeps what people
/// wrote, and merges into an `.mcp.json` that has other servers.
#[test]
fn ai_init_is_idempotent_and_keeps_what_people_wrote() {
    // It reads the project with cargo.
    if !has_command("ai") || !toolchain("ai_init_is_idempotent_and_keeps_what_people_wrote") {
        return;
    }
    let dir = TempDir::new("ai-init");
    new_package(&dir, "agents", "");
    dir.write("AGENTS.md", "# House rules\n\nKeep me exactly.\n");
    dir.write("CLAUDE.md", "Personal note: keep me too.\n");
    dir.write(
        ".mcp.json",
        "{\n  \"mcpServers\": {\n    \"other\": {\"command\": \"other-server\", \"args\": [\"--x\"]}\n  }\n}\n",
    );
    let out = giong(["ai", "init", "--json"]).dir(dir.path()).run();
    out.report("ai");
    out.expect_code(0);
    let agents = dir.read("AGENTS.md");
    assert!(
        agents.contains("# House rules\n\nKeep me exactly.\n"),
        "{agents}"
    );
    assert!(dir
        .read("CLAUDE.md")
        .contains("Personal note: keep me too."));
    let mcp: Value = giong_json::parse(&dir.read(".mcp.json")).expect(".mcp.json is JSON");
    assert_eq!(
        mcp["mcpServers"]["other"]["command"], "other-server",
        "another MCP server was dropped: {mcp:#}"
    );
    // giong's own server only once `giong mcp` exists: a server entry that
    // exits at once would break the agent's MCP connection.
    let has_giong = mcp["mcpServers"].get("giong").is_some();
    assert_eq!(
        has_giong,
        has_command("mcp"),
        "giong's server is listed exactly when `giong mcp` exists: {mcp:#}"
    );
    let first = snapshot(dir.path());
    giong(["ai", "init", "--json"])
        .dir(dir.path())
        .run()
        .expect_code(0);
    assert_eq!(
        snapshot(dir.path()),
        first,
        "a second giong ai init changed files"
    );
    // Dry run on a fresh package writes nothing.
    let fresh = TempDir::new("ai-dry");
    new_package(&fresh, "dry", "");
    let before = snapshot(fresh.path());
    giong(["ai", "init", "--dry-run", "--json"])
        .dir(fresh.path())
        .run()
        .expect_code(0);
    assert_eq!(
        snapshot(fresh.path()),
        before,
        "ai init --dry-run wrote files"
    );
}

/// A `.mcp.json` that is not JSON is the person's file: it is not replaced.
#[test]
fn ai_init_does_not_replace_a_broken_mcp_json() {
    if !has_command("ai") {
        return;
    }
    let dir = TempDir::new("ai-broken-mcp");
    new_package(&dir, "broken", "");
    let broken = "{ \"mcpServers\": { \"mine\": { \"command\": \"x\" }, }\n";
    dir.write(".mcp.json", broken);
    let out = giong(["ai", "init", "--json"]).dir(dir.path()).run();
    let v = out.report("ai");
    assert_eq!(
        dir.read(".mcp.json"),
        broken,
        "a broken .mcp.json was replaced: {v:#}"
    );
    assert!(
        v.get("error").is_some() || !v["findings"].as_array().unwrap().is_empty(),
        "the broken .mcp.json was skipped without a word: {v:#}"
    );
}

/// A file giong cannot read as UTF-8 is someone's file: left byte for byte.
#[test]
fn ai_init_leaves_files_it_cannot_read_alone() {
    if !has_command("ai") {
        return;
    }
    let dir = TempDir::new("ai-latin1");
    new_package(&dir, "latin", "");
    let agents: &[u8] = b"# Mes r\xe8gles\nNe pas effacer.\n";
    let mcp: &[u8] = b"{\"mcpServers\":{\"db\":{\"command\":\"psql\",\"note\":\"caf\xe9\"}}}";
    std::fs::write(dir.join("AGENTS.md"), agents).unwrap();
    std::fs::write(dir.join(".mcp.json"), mcp).unwrap();
    let out = giong(["ai", "init", "--json"]).dir(dir.path()).run();
    out.report("ai");
    assert_eq!(
        std::fs::read(dir.join("AGENTS.md")).unwrap(),
        agents,
        "{}",
        out.dump()
    );
    assert_eq!(
        std::fs::read(dir.join(".mcp.json")).unwrap(),
        mcp,
        "{}",
        out.dump()
    );
    // It reads the project with cargo before it says what it wrote.
    if !toolchain("ai_init_leaves_files_it_cannot_read_alone") {
        return;
    }
    // The second run writes nothing, and does not call the two files current.
    let out = giong(["ai", "init"]).dir(dir.path()).run();
    assert!(
        out.stdout.contains("Nothing written.") && !out.stdout.contains("are current"),
        "{}",
        out.dump()
    );
}

/// `CLAUDE.md -> AGENTS.md` is a common setup: one file, written once, the
/// same on every later run, and never importing itself.
#[cfg(unix)]
#[test]
fn ai_init_with_claude_md_linked_to_agents_md() {
    // It reads the project with cargo.
    if !has_command("ai") || !toolchain("ai_init_with_claude_md_linked_to_agents_md") {
        return;
    }
    let dir = TempDir::new("ai-symlink");
    new_package(&dir, "linked", "");
    dir.write("AGENTS.md", "# My rules\nKeep this.\n");
    std::os::unix::fs::symlink("AGENTS.md", dir.join("CLAUDE.md")).unwrap();
    giong(["ai", "init"]).dir(dir.path()).run().expect_code(0);
    let first = dir.read("AGENTS.md");
    assert!(first.starts_with("# My rules\nKeep this.\n"), "{first}");
    assert!(first.contains("giong:begin"), "no giong block: {first}");
    assert!(
        !first.contains("@AGENTS.md"),
        "AGENTS.md imports itself: {first}"
    );
    for _ in 0..2 {
        giong(["ai", "init"]).dir(dir.path()).run().expect_code(0);
        assert_eq!(dir.read("AGENTS.md"), first, "not idempotent");
    }
    assert!(std::fs::symlink_metadata(dir.join("CLAUDE.md"))
        .unwrap()
        .file_type()
        .is_symlink());
}

/// Every `giong <command>` the agent files name is a command this build has:
/// an agent told to run a missing command wastes a turn on E5000.
#[test]
fn agent_files_name_only_commands_that_exist() {
    // It reads the project with cargo.
    if !has_command("ai") || !toolchain("agent_files_name_only_commands_that_exist") {
        return;
    }
    let dir = TempDir::new("ai-commands");
    new_package(&dir, "cmds", "");
    giong(["ai", "init"]).dir(dir.path()).run().expect_code(0);
    let have = crate::harness::commands();
    let mut text = String::new();
    for f in [
        "AGENTS.md",
        "CLAUDE.md",
        ".mcp.json",
        ".cursor/rules/giong.mdc",
    ] {
        if let Ok(t) = std::fs::read_to_string(dir.join(f)) {
            text.push_str(&t);
        }
    }
    let mut missing = Vec::new();
    for (i, _) in text.match_indices("giong ") {
        let word: String = text[i + 6..]
            .chars()
            .take_while(|c| c.is_ascii_lowercase())
            .collect();
        // Prose like "giong is" is not a command; a known command word is.
        if word.len() > 1 && !have.contains(&word) && looks_like_command(&text, i) {
            missing.push(word);
        }
    }
    let mcp: Value = std::fs::read_to_string(dir.join(".mcp.json"))
        .map(|t| giong_json::parse(&t).unwrap())
        .unwrap_or(Value::Null);
    if let Some(args) = mcp["mcpServers"]["giong"]["args"].as_array() {
        let w = args[0].as_str().unwrap().to_string();
        if !have.contains(&w) {
            missing.push(w);
        }
    }
    missing.sort();
    missing.dedup();
    assert!(
        missing.is_empty(),
        "the agent files name missing commands {missing:?}\n{text}"
    );
}

/// `giong x` inside backticks or at the start of a code line.
fn looks_like_command(text: &str, i: usize) -> bool {
    let before = &text[..i];
    before.ends_with('`') || before.ends_with("\n") || before.ends_with("$ ")
}

/// `giong fix` applies the compiler's machine-applicable suggestion, writes
/// nothing with --dry-run, and has nothing left to do on a second run.
#[test]
fn fix_applies_what_the_compiler_suggests_and_dry_run_writes_nothing() {
    // It reads the project with cargo.
    if !has_command("fix")
        || !toolchain("fix_applies_what_the_compiler_suggests_and_dry_run_writes_nothing")
    {
        return;
    }
    let dir = TempDir::new("fix");
    new_package(&dir, "fixme", "");
    let src = "use std::collections::HashMap;\n\nfn main() {\n    println!(\"hi\");\n}\n";
    dir.write("src/main.rs", src);
    let out = giong(["fix", "--dry-run", "--json"])
        .dir(dir.path())
        .timeout(Duration::from_secs(300))
        .run();
    out.report("fix");
    assert_eq!(
        dir.read("src/main.rs"),
        src,
        "fix --dry-run changed the file"
    );
    let out = giong(["fix", "--json"])
        .dir(dir.path())
        .timeout(Duration::from_secs(300))
        .run();
    out.report("fix");
    let fixed = dir.read("src/main.rs");
    assert!(
        !fixed.contains("HashMap"),
        "the unused import stayed:\n{fixed}"
    );
    assert!(fixed.contains("println!(\"hi\")"));
    let out = giong(["fix", "--json"])
        .dir(dir.path())
        .timeout(Duration::from_secs(300))
        .run();
    out.report("fix");
    assert_eq!(
        dir.read("src/main.rs"),
        fixed,
        "a second giong fix changed the file again"
    );
}

/// The last thing `giong fix` does is what `cargo fmt` would, which
/// `giong check` warns about (GIONG-E5078): in every file, also those no
/// other fix touched, and with --dry-run only on the screen.
#[test]
fn fix_formats_the_code_and_dry_run_only_says_so() {
    let test = "fix_formats_the_code_and_dry_run_only_says_so";
    if !toolchain(test) || !has_rustfmt(test) {
        return;
    }
    let dir = TempDir::new("fix-fmt");
    new_package(&dir, "fixme", "");
    let main = "mod other;\n\nfn main() {\n    other::hi()\n}\n";
    let other = "pub fn hi() { println!( \"hi\" ) }\n";
    dir.write("src/main.rs", main);
    dir.write("src/other.rs", other);
    let fix = |extra: &[&str]| {
        let mut run = giong(["fix", "--json"]).dir(dir.path());
        for a in extra {
            run = run.arg(*a);
        }
        let out = run.timeout(Duration::from_secs(300)).run();
        let v = out.report("fix");
        out.expect_code(0);
        v
    };
    let v = fix(&["--dry-run"]);
    assert_eq!(v["data"]["formatted"], json!(["src/other.rs"]), "{v:#}");
    assert_eq!(dir.read("src/other.rs"), other, "--dry-run wrote the file");
    let v = fix(&[]);
    assert_eq!(v["data"]["formatted"], json!(["src/other.rs"]), "{v:#}");
    assert_eq!(v["data"]["files"], json!(["src/other.rs"]), "{v:#}");
    assert_eq!(
        dir.read("src/other.rs"),
        "pub fn hi() {\n    println!(\"hi\")\n}\n"
    );
    assert_eq!(dir.read("src/main.rs"), main);
    let v = fix(&[]);
    assert_eq!(v["data"]["formatted"], json!([]), "{v:#}");
}

/// `cargo fmt` follows `#[path]` out of the project, where `giong fix` writes
/// nothing: it formatted that file too, without a word. `giong check` said "No
/// problems found" when it was the only one that differs.
#[test]
fn a_file_outside_the_project_is_named_and_not_formatted() {
    let test = "a_file_outside_the_project_is_named_and_not_formatted";
    if !toolchain(test) || !has_rustfmt(test) {
        return;
    }
    let dir = TempDir::new("fix-outside");
    let main = "#[path = \"../../shared.rs\"]\nmod shared;\n\nfn main() {\n    shared::hi()\n}\n";
    let shared = "pub fn hi() { println!( \"hi\" ) }\n";
    dir.write(
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    );
    dir.write("app/src/main.rs", main);
    dir.write("shared.rs", shared);
    let run = |command: &str| {
        let out = giong([command, "--json"])
            .dir(dir.join("app"))
            .timeout(Duration::from_secs(300))
            .run();
        let v = out.report(command);
        out.expect_code(0);
        v
    };
    let v = run("check");
    assert_eq!(v["findings"][0]["code"], "GIONG-E5078", "{v:#}");
    let named = v["data"]["unformatted"][0].as_str().unwrap();
    assert!(named.ends_with("/shared.rs"), "{named}");
    assert!(Path::new(named).is_absolute(), "{named}");

    dir.write("app/src/main.rs", &main.replace("()\n}", "( )\n}"));
    let v = run("fix");
    assert_eq!(dir.read("shared.rs"), shared, "written outside the project");
    assert_eq!(v["data"]["formatted"], json!([]), "{v:#}");
    let found = &v["findings"][0];
    assert_eq!(found["code"], "GIONG-E5081", "{v:#}");
    assert!(found["detail"].as_str().unwrap().contains("shared.rs"));
}

/// The arguments for cargo choose what is formatted too: `--exclude` and
/// `--manifest-path` left a package out of the fixes, and its files were
/// formatted all the same.
#[test]
fn fix_formats_only_the_packages_that_its_arguments_choose() {
    let test = "fix_formats_only_the_packages_that_its_arguments_choose";
    if !toolchain(test) || !has_rustfmt(test) {
        return;
    }
    let dir = TempDir::new("fix-chosen");
    dir.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"api\", \"legacy\"]\nresolver = \"2\"\n",
    );
    for name in ["api", "legacy"] {
        dir.write(
            &format!("{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        );
    }
    let source = "pub fn hi() {  }\n";
    for chosen in [
        &["--workspace", "--exclude", "legacy"][..],
        &["--workspace", "--exclude=leg*"],
        &["--manifest-path", "api/Cargo.toml"],
    ] {
        for name in ["api", "legacy"] {
            dir.write(&format!("{name}/src/lib.rs"), source);
        }
        let mut run = giong(["fix", "--json", "--"]).dir(dir.path());
        for a in chosen {
            run = run.arg(*a);
        }
        let out = run.timeout(Duration::from_secs(300)).run();
        let v = out.report("fix");
        out.expect_code(0);
        let formatted = &v["data"]["formatted"];
        assert_eq!(formatted, &json!(["api/src/lib.rs"]), "{chosen:?}: {v:#}");
        assert_eq!(dir.read("legacy/src/lib.rs"), source, "{chosen:?}");
        assert_eq!(dir.read("api/src/lib.rs"), "pub fn hi() {}\n");
    }
}

/// A project in which most files differ from what `cargo fmt` writes stays as
/// it is, whichever of its packages are chosen and whatever its CI runs: that
/// check may use another toolchain or other options than the `cargo fmt` here,
/// and refuse every file that it wrote.
#[test]
fn fix_leaves_a_project_in_a_style_of_its_own_as_it_is() {
    let test = "fix_leaves_a_project_in_a_style_of_its_own_as_it_is";
    if !toolchain(test) || !has_rustfmt(test) {
        return;
    }
    let dir = TempDir::new("fix-own-style");
    dir.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"api\", \"db\"]\nresolver = \"2\"\n",
    );
    // Eight files each: few enough to format, were they the whole project.
    let own = "pub fn hi()\n{\n  println!( \"hi\" )\n}\n";
    let modules: String = (0..7).map(|i| format!("pub  mod m{i};\n")).collect();
    for name in ["api", "db"] {
        dir.write(
            &format!("{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        );
        dir.write(&format!("{name}/src/lib.rs"), &modules);
        for i in 0..7 {
            dir.write(&format!("{name}/src/m{i}.rs"), own);
        }
    }
    let run = |args: &[&str]| {
        let mut run = giong([args[0], "--json"]).dir(dir.path());
        for a in &args[1..] {
            run = run.arg(*a);
        }
        let out = run.timeout(Duration::from_secs(300)).run();
        let v = out.report(args[0]);
        out.expect_code(0);
        assert_eq!(v["findings"][0]["code"], "GIONG-E5078", "{args:?}: {v:#}");
        let title = v["findings"][0]["title"].as_str().unwrap();
        assert!(title.contains("16 of its 16 files"), "{args:?}: {title}");
        v
    };
    let severity = |v: &Value| v["findings"][0]["severity"].as_str().unwrap().to_string();
    assert_eq!(severity(&run(&["check"])), "info");
    dir.write(
        ".github/workflows/ci.yml",
        "      - uses: dtolnay/rust-toolchain@nightly\n      - run: cargo fmt --all -- --check\n",
    );
    let v = run(&["check"]);
    assert_eq!(severity(&v), "warning");
    let fix = v["findings"][0]["fix"].as_str().unwrap();
    assert!(fix.contains("cargo fmt formats"), "{fix}");
    assert!(fix.contains("giong fix does not"), "{fix}");

    for chosen in [
        &[][..],
        &["--dry-run"],
        &["--", "-p", "api"],
        &["--", "--manifest-path", "api/Cargo.toml"],
        &["--", "--workspace", "--exclude", "db"],
    ] {
        let v = run(&[&["fix"], chosen].concat());
        assert_eq!(severity(&v), "info");
        assert_eq!(v["data"]["formatted"], json!([]), "{chosen:?}: {v:#}");
        let fix = v["findings"][0]["fix"].as_str().unwrap();
        assert!(fix.contains("cargo fmt formats"), "{fix}");
        assert_eq!(dir.read("api/src/m0.rs"), own, "{chosen:?}");
        assert_eq!(dir.read("db/src/m0.rs"), own, "{chosen:?}");
    }
}

/// Code that does not compile is somebody's work in the middle: nothing in it
/// is written, its formatting included.
#[test]
fn fix_does_not_format_code_that_does_not_compile() {
    let test = "fix_does_not_format_code_that_does_not_compile";
    if !toolchain(test) || !has_rustfmt(test) {
        return;
    }
    let dir = TempDir::new("fix-broken-fmt");
    new_package(&dir, "fixme", "");
    let main = "fn main() { let _x: u32 = \"no\" ; }\n";
    dir.write("src/main.rs", main);
    let out = giong(["fix", "--json"])
        .dir(dir.path())
        .timeout(Duration::from_secs(300))
        .run();
    let v = out.report("fix");
    out.expect_code(1);
    assert_eq!(v["findings"][0]["code"], "GIONG-E5081", "{v:#}");
    assert_eq!(v["data"]["formatted"], json!([]), "{v:#}");
    assert_eq!(dir.read("src/main.rs"), main);
}

/// `giong test`: a failing test is a finding with its name and exit 1, a
/// green suite exit 0, and .env reaches the tests (values with spaces too).
#[test]
fn test_reports_failures_by_name_and_loads_dotenv() {
    // It reads the project with cargo.
    if !has_command("test") || !toolchain("test_reports_failures_by_name_and_loads_dotenv") {
        return;
    }
    let dir = TempDir::new("gtest");
    new_package(&dir, "tested", "");
    dir.write(".env", "GIONG_E2E_FROM_DOTENV=\"two words\"\n");
    dir.write(
        "src/main.rs",
        "fn main() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn sees_dotenv() {\n        \
         assert_eq!(std::env::var(\"GIONG_E2E_FROM_DOTENV\").unwrap(), \"two words\");\n    }\n\n    \
         #[test]\n    fn this_one_fails() {\n        panic!(\"on purpose\");\n    }\n}\n",
    );
    let out = giong(["test", "--json"])
        .dir(dir.path())
        .env_remove("GIONG_E2E_FROM_DOTENV")
        .timeout(Duration::from_secs(300))
        .run();
    let v = out.report("test");
    out.expect_code(1);
    let text = v.to_string();
    assert!(text.contains("this_one_fails"), "{v:#}");
    assert!(
        !text.contains("sees_dotenv\""),
        "the .env test failed: {v:#}"
    );
    let src = dir
        .read("src/main.rs")
        .replace("panic!(\"on purpose\");", "");
    dir.write("src/main.rs", &src);
    let out = giong(["test", "--json"])
        .dir(dir.path())
        .env_remove("GIONG_E2E_FROM_DOTENV")
        .timeout(Duration::from_secs(300))
        .run();
    out.report("test");
    out.expect_code(0);
}

/// Security point 1: a new service listens on loopback while it is being
/// developed, so café or office Wi-Fi cannot reach it, its request log or
/// its giong-mcp port. Only the Dockerfile, where a container needs it, may
/// say 0.0.0.0.
#[test]
fn a_new_service_listens_on_loopback_outside_its_container() {
    if !has_command("new") {
        return;
    }
    for template in ["web", "grpc", "worker"] {
        let dir = TempDir::new("new-loopback");
        let out = new_local(dir.path(), "svc", &["--template", template]);
        out.report("new");
        out.expect_code(0);
        let p = dir.join("svc");
        let example = std::fs::read_to_string(p.join(".env.example")).unwrap_or_default();
        for line in example.lines() {
            let line = line.trim();
            assert!(
                line.starts_with('#') || !line.contains("0.0.0.0"),
                "{template}: .env.example says {line:?}"
            );
        }
        // Code, not the doc comment that says how to open it to the network.
        let bad: Vec<String> = grep_files(&p.join("src"), "rs", "0.0.0.0")
            .iter()
            .flat_map(|f| {
                let text = std::fs::read_to_string(f).unwrap();
                text.lines()
                    .filter(|l| !l.trim_start().starts_with("//") && l.contains("0.0.0.0"))
                    .map(|l| format!("{}: {}", f.display(), l.trim()))
                    .collect::<Vec<_>>()
            })
            .collect();
        assert!(bad.is_empty(), "{template}: {bad:#?}");
    }
}
