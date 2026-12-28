//! `giong add <postgres|mysql|redis>` in projects as `giong new` writes them
//! and in others: what it writes, what it prints, what it refuses, and that a
//! project with the printed lines put in builds.

use std::path::{Path, PathBuf};
use std::time::Duration;

use giong_json::Value;

#[cfg(unix)]
use crate::harness::path_with;
use crate::harness::{fake_tool, giong, slow_enabled, toolchain, Out, TempDir};
use crate::new_ai::{cargo, new_local, snapshot, workspace};

/// A project of `giong new` on the crates of this repository.
fn project(dir: &TempDir, name: &str, extra: &[&str]) -> PathBuf {
    let mut all = vec!["--no-ai"];
    all.extend_from_slice(extra);
    new_local(dir.path(), name, &all).expect_code(0);
    dir.join(name)
}

fn add(dir: &Path, args: &[&str]) -> Out {
    giong([&["add", "--json"], args].concat())
        .dir(dir)
        .timeout(Duration::from_secs(120))
        .run()
}

/// The data of a run that has to succeed.
fn added(dir: &Path, args: &[&str]) -> Value {
    let out = add(dir, args);
    let v = out.report("add");
    out.expect_code(0);
    v["data"].clone()
}

/// The code and the fix of a run that has to fail and change nothing.
fn refused(dir: &Path, args: &[&str]) -> (String, String) {
    let before = snapshot(dir);
    let out = add(dir, args);
    let v = out.report("add");
    out.expect_code(2);
    assert_eq!(snapshot(dir), before, "{args:?} changed something");
    let text = |key: &str| v["error"][key].as_str().unwrap().to_string();
    (
        text("code"),
        format!("{}. {}", text("message"), text("fix")),
    )
}

fn list(v: &Value) -> Vec<&str> {
    let all = v.as_array().unwrap().iter();
    all.map(|f| f.as_str().or(f["file"].as_str()).unwrap())
        .collect()
}

/// Puts every snippet that names a line at its place, as a person would, and
/// gives how many have their place in words only.
fn put_lines(root: &Path, data: &Value) -> usize {
    let mut words = 0;
    let snippets = data["snippets"].as_array().unwrap();
    // From the end of each file up, so the line numbers stay right.
    let mut all: Vec<&Value> = snippets.iter().collect();
    all.sort_by_key(|s| std::cmp::Reverse(s["line"].as_u64()));
    for s in all {
        let Some(n) = s["line"].as_u64() else {
            assert!(s["where"].is_string(), "{s}");
            words += 1;
            continue;
        };
        let n = n as usize;
        let path = root.join(s["file"].as_str().unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        let new = s["text"].as_str().unwrap();
        let named = ["after", "before", "replace"]
            .iter()
            .find_map(|k| s[*k].as_str().map(|line| (*k, line)));
        let (how, line) = named.unwrap_or_else(|| panic!("no place: {s}"));
        assert_eq!(lines[n - 1].trim(), line, "{s}");
        match how {
            "after" => lines.insert(n, new),
            "before" => lines.insert(n - 1, new),
            _ => lines[n - 1] = new,
        }
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    }
    words
}

/// The whole of what the command does to a project without a store, the same
/// said by `--dry-run`, and nothing more the second time.
#[test]
fn it_adds_the_pieces_once_and_dry_run_says_the_same() {
    if !toolchain("it_adds_the_pieces_once_and_dry_run_says_the_same") {
        return;
    }
    let dir = TempDir::new("add-once");
    let app = project(&dir, "svc", &["--db", "none"]);
    // A file of the person's own values: only the new key is added to it.
    std::fs::write(app.join(".env"), "LISTEN=127.0.0.1:9000\nMINE=1\n").unwrap();
    let before = snapshot(&app);
    let mut told = added(&app, &["postgres", "--dry-run"]);
    assert_eq!(snapshot(&app), before, "--dry-run wrote something");
    assert_eq!(told["dry_run"], true);

    let did = added(&app, &["postgresql"]);
    told.as_object_mut()
        .unwrap()
        .insert("dry_run", giong_json::json!(false));
    assert_eq!(told, did, "--dry-run said something else");
    assert_eq!(
        list(&did["changed"]),
        ["Cargo.toml", ".env.example", ".env"]
    );
    assert_eq!(
        list(&did["created"]),
        [
            "build.rs",
            "src/migrations.rs",
            "migrations/0001_init.sql",
            "src/users.rs"
        ]
    );
    assert_eq!(did["next"][0], "giong db up");

    // What it wrote is what giong new writes for this store.
    let whole = project(&dir, "whole/svc", &["--db", "postgres"]);
    for file in list(&did["created"]).into_iter().chain([".env.example"]) {
        let read = |p: &Path| std::fs::read_to_string(p.join(file)).unwrap();
        assert_eq!(read(&app), read(&whole), "{file}");
    }
    assert_eq!(
        std::fs::read_to_string(app.join(".env")).unwrap(),
        "LISTEN=127.0.0.1:9000\nMINE=1\n\
         DATABASE_URL=postgres://postgres:postgres@127.0.0.1:5432/svc\n"
    );
    // Nothing else moved: every file that was there is, but for the added
    // lines.
    let after = snapshot(&app);
    for (path, old) in &before {
        let (_, new) = after.iter().find(|(p, _)| p == path).unwrap();
        let (old, new) = (
            String::from_utf8_lossy(old).into_owned(),
            String::from_utf8_lossy(new).into_owned(),
        );
        let mut rest = new.lines();
        for line in old.lines() {
            assert!(rest.any(|l| l == line), "{}: {line}", path.display());
        }
    }

    let again = added(&app, &["pg"]);
    assert_eq!(snapshot(&app), after, "the second run changed something");
    assert_eq!(again["already_there"], true);
    // The lines are not in the code yet, so they are said again, also when
    // the work on the tables went on.
    assert_eq!(again["snippets"], did["snippets"]);
    std::fs::write(app.join("migrations/0002_more.sql"), "SELECT 1;\n").unwrap();
    let again = added(&app, &["postgres"]);
    assert_eq!(again["snippets"], did["snippets"]);
    // Once the code uses the crate, there is nothing to say; neither is
    // there in a project that was made with the store.
    put_lines(&app, &again);
    for done in [&app, &whole] {
        let v = added(done, &["postgres"]);
        assert_eq!(v["already_there"], true);
        assert_eq!(list(&v["created"]).len() + list(&v["changed"]).len(), 0);
        assert_eq!(v["snippets"].as_array().unwrap().len(), 0, "{v:#}");
    }
}

/// Only what is missing is added, and a file of the person's own is named
/// and left as it is.
#[test]
fn it_fills_the_gaps_and_leaves_files_alone() {
    if !toolchain("it_fills_the_gaps_and_leaves_files_alone") {
        return;
    }
    let dir = TempDir::new("add-gaps");
    let app = project(&dir, "svc", &["--db", "none"]);
    std::fs::write(app.join("src/users.rs"), "// mine\n").unwrap();
    std::fs::write(app.join("build.rs"), "fn main() {}\n").unwrap();
    std::fs::remove_file(app.join(".env.example")).unwrap();
    let v = added(&app, &["mysql"]);
    assert_eq!(list(&v["left_alone"]), ["build.rs", "src/users.rs"]);
    let read = |file: &str| std::fs::read_to_string(app.join(file)).unwrap();
    assert_eq!(read("src/users.rs"), "// mine\n");
    assert_eq!(read("build.rs"), "fn main() {}\n");
    // Parts of a set are not written without the others: no module that
    // reads what no build script wrote. The first migration waits for SQL.
    assert!(!app.join("src/migrations.rs").exists());
    assert!(read("migrations/0001_init.sql")
        .lines()
        .all(|l| l.is_empty() || l.starts_with("--")));
    assert!(read(".env.example").contains("DATABASE_URL=mysql://root:mysql@127.0.0.1:3306/svc\n"));
    let next: Vec<&str> = list(&v["next"]);
    assert_eq!(next[..2], ["giong db up", "giong db migrate"]);
    assert!(
        !v["snippets"].to_string().contains("migrations"),
        "{:#}",
        v["snippets"]
    );

    // Migrations that are there stay the only ones.
    let app = project(&dir, "other", &["--db", "none"]);
    std::fs::create_dir(app.join("migrations")).unwrap();
    std::fs::write(app.join("migrations/0001_orders.sql"), "SELECT 1;\n").unwrap();
    let v = added(&app, &["postgres"]);
    assert_eq!(list(&v["created"]), ["build.rs", "src/migrations.rs"]);

    // `mod users;` is users/mod.rs here: a users.rs beside it would stop the
    // project from building.
    let app = project(&dir, "folder", &["--db", "none"]);
    std::fs::create_dir(app.join("src/users")).unwrap();
    std::fs::write(app.join("src/users/mod.rs"), "// mine\n").unwrap();
    let v = added(&app, &["postgres"]);
    assert_eq!(list(&v["left_alone"]), ["src/users/mod.rs"]);
    assert!(!app.join("src/users.rs").exists());

    // The project's own name begins with the crate's: its code does not use
    // the crate for that.
    let app = project(&dir, "giong-redis-demo", &["--db", "none"]);
    let v = added(&app, &["redis"]);
    assert_eq!(list(&v["created"]), ["src/counters.rs"]);
    assert!(!v["snippets"].as_array().unwrap().is_empty(), "{v:#}");

    // A project that has giong only through giong-web gets it too: the
    // migrations run on it.
    dir.write(
        "small/Cargo.toml",
        &format!(
            "[package]\nname = \"small\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\ngiong-web = {{ path = '{}/giong-web' }}\n",
            workspace().display()
        ),
    );
    dir.write("small/src/main.rs", "fn main() {}\n");
    let v = added(&dir.join("small"), &["postgres"]);
    assert_eq!(v["changed"][0]["added"], "giong, giong-postgres");
    assert!(dir.read("small/Cargo.toml").contains(&format!(
        "\ngiong = {{ path = '{}' }}\n",
        workspace().display()
    )));
}

/// The template's build script stops the build at a file of `migrations/`
/// that is not named as giong names them: a project that keeps those of
/// another tool there gets none, and is told why.
#[test]
fn migrations_of_another_tool_do_not_stop_the_build() {
    if !toolchain("migrations_of_another_tool_do_not_stop_the_build") {
        return;
    }
    let dir = TempDir::new("add-foreign");
    for (tool, file) in [
        ("migrate", "000001_create_users.up.sql"),
        ("refinery", "V1__init.sql"),
    ] {
        let app = project(&dir, tool, &["--db", "none"]);
        std::fs::create_dir(app.join("migrations")).unwrap();
        std::fs::write(app.join("migrations").join(file), "SELECT 1;\n").unwrap();
        let v = added(&app, &["postgres"]);
        assert_eq!(list(&v["created"]).len(), 0, "{v:#}");
        assert_eq!(list(&v["left_alone"]), ["migrations"]);
        let why = v["left_alone"][0]["why"].as_str().unwrap();
        assert!(why.contains(file) && why.contains("not embedded"), "{why}");
        // Nor is it sent to what refuses the name too.
        assert_eq!(list(&v["next"])[0], "giong db up");
        let rest = format!("{}{}", v["snippets"], v["next"]);
        assert!(!rest.contains("migrat"), "{rest}");
    }
}

/// The project's Cargo.toml with giong as `rt` and giong-postgres as `pg`, and
/// its code calling giong so.
fn with_other_names(app: &Path) {
    let edit = |file: &str, what: &str, with: &str| {
        let path = app.join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        let named = text.replace(what, with);
        std::fs::write(&path, &named).unwrap();
        named != text
    };
    // As `giong new` writes it: on Windows with a `\\?\` before the drive.
    let at = std::fs::canonicalize(workspace()).unwrap();
    let at = at.display();
    let names = format!(
        "\nrt = {{ package = \"giong\", path = '{at}' }}\n\
         pg = {{ package = \"giong-postgres\", path = '{at}/giong-postgres' }}\n"
    );
    let own = format!("\ngiong = {{ path = '{at}' }}\n");
    assert!(edit("Cargo.toml", &own, &names), "no {own:?}");
    for file in [
        "src/lib.rs",
        "src/main.rs",
        "src/hello.rs",
        "tests/service.rs",
    ] {
        edit(file, "giong::", "rt::");
    }
}

/// Crates that Cargo.toml keeps under other names: what is written and
/// printed calls them so, and code that does uses the store. The word alone,
/// as a variable or in a text, does not.
#[test]
fn a_crate_is_called_by_the_name_the_project_gives_it() {
    if !toolchain("a_crate_is_called_by_the_name_the_project_gives_it") {
        return;
    }
    let dir = TempDir::new("add-named");
    let app = project(&dir, "svc", &["--db", "none"]);
    with_other_names(&app);
    let lib = std::fs::read_to_string(app.join("src/lib.rs")).unwrap();
    let word = "\npub fn known(pg: &str) -> bool {\n    pg.starts_with(\"pg://\")\n}\n";
    dir.write("svc/src/lib.rs", &(lib + word));
    let v = added(&app, &["postgres"]);
    let files = list(&v["created"]);
    assert!(files.contains(&"src/migrations.rs") && files.contains(&"src/users.rs"));
    let mut code = v["snippets"].to_string();
    for file in files.iter().filter(|f| f.ends_with(".rs")) {
        code += &std::fs::read_to_string(app.join(file)).unwrap();
    }
    let line = |name: &str| code.lines().find(|l| l.contains(name));
    for name in ["giong::", "giong_postgres::"] {
        assert_eq!(line(name), None);
    }
    for name in ["rt::block_on(", "rt::spawn(", "use pg::{", "pg::Pool"] {
        assert!(line(name).is_some(), "{name}");
    }
    assert_eq!(added(&app, &["postgres"])["snippets"], v["snippets"]);
    // Once the code has them, there is nothing to say.
    put_lines(&app, &v);
    let again = added(&app, &["postgres"]);
    assert_eq!(again["already_there"], true);
    assert_eq!(again["snippets"].as_array().unwrap().len(), 0, "{again:#}");

    // What the example derives finds serde under its own name only.
    let app = project(&dir, "data", &["--db", "none"]);
    let manifest = dir.read("data/Cargo.toml");
    let other = manifest.replace("\nserde = { ", "\ndata = { package = \"serde\", ");
    assert_ne!(other, manifest);
    dir.write("data/Cargo.toml", &other);
    let v = added(&app, &["redis"]);
    assert!(list(&v["created"]).is_empty(), "{v:#}");
    let out = giong(["add", "redis"]).dir(&app).run();
    assert!(
        out.stdout.contains("Cargo.toml calls it data"),
        "{}",
        out.dump()
    );
}

/// One SQL database per project, as `giong new` has it: refused by the crate
/// and by the address, with a way on that works. Redis goes beside any.
#[test]
fn a_second_sql_database_is_refused() {
    if !toolchain("a_second_sql_database_is_refused") {
        return;
    }
    let dir = TempDir::new("add-second");
    let app = project(&dir, "svc", &[]);
    let (code, text) = refused(&app, &["postgres"]);
    assert_eq!(code, "GIONG-E5032");
    assert!(text.contains("svc is on SQLite"), "{text}");
    // The command it names, run where it was read.
    let command = "giong new ../svc-postgres --db postgres";
    assert!(text.contains(command), "{text}");
    let words: Vec<&str> = command.split(' ').skip(1).collect();
    giong(words)
        .arg("--no-git")
        .dir(&app)
        .timeout(Duration::from_secs(120))
        .run()
        .expect_code(0);
    assert!(dir.join("svc-postgres/src/users.rs").exists());
    let v = added(&app, &["valkey"]);
    assert_eq!(list(&v["created"]), ["src/counters.rs"]);

    let app = project(&dir, "maria", &["--db", "mysql"]);
    let (code, text) = refused(&app, &["postgres"]);
    assert_eq!(code, "GIONG-E5032");
    assert!(text.contains("maria is on MySQL"), "{text}");

    // The address alone says it too, in `.env` before `.env.example`; what it
    // holds is not repeated.
    let app = project(&dir, "plain", &["--db", "none"]);
    std::fs::write(
        app.join(".env"),
        "A=1\nDATABASE_URL=mysql://root:hunter2@h/db\n",
    )
    .unwrap();
    let (code, text) = refused(&app, &["postgres"]);
    assert_eq!(code, "GIONG-E5032");
    assert!(text.contains(".env (line 2) is a mysql address"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
    added(&app, &["mysql"]);

    // A scheme that giong-mysql does not read is no address of its database.
    let app = project(&dir, "sky", &["--db", "none"]);
    let env = |scheme: &str| {
        let text = format!("DATABASE_URL={scheme}://root:hunter2@h/db\n");
        std::fs::write(app.join(".env"), text).unwrap();
    };
    env("mariadb");
    let (code, text) = refused(&app, &["mysql"]);
    assert_eq!(code, "GIONG-E5032");
    assert!(text.contains("change the scheme"), "{text}");
    env("mysql");
    added(&app, &["mysql"]);
}

/// A workspace: the store goes into the member of the directory, in the form
/// giong has there; at the root the members are named.
#[test]
fn in_a_workspace_it_works_on_the_member() {
    if !toolchain("in_a_workspace_it_works_on_the_member") {
        return;
    }
    let dir = TempDir::new("add-members");
    let root = dir.path().to_path_buf();
    let giong_at = workspace();
    dir.write(
        "Cargo.toml",
        &format!(
            "[workspace]\nresolver = \"2\"\nmembers = [\"api\"]\n\n[workspace.dependencies]\n\
             # The runtime.\ngiong = {{ path = '{}' }}\n",
            giong_at.display()
        ),
    );
    let member = |name: &str| {
        dir.write(
            &format!("{name}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\ngiong.workspace = true # the root says which\n"
            ),
        );
        dir.write(&format!("{name}/src/main.rs"), "fn main() {}\n");
    };
    member("api");
    // The only member on giong is the one that is meant.
    let v = added(&root, &["redis"]);
    assert_eq!(v["package"], "api");
    assert_eq!(list(&v["changed"]), ["Cargo.toml", "api/Cargo.toml"]);
    assert_eq!(list(&v["created"]), ["api/.env.example"]);
    assert_eq!(v["next"][0], "cd api");
    assert!(dir
        .read("api/Cargo.toml")
        .ends_with("giong.workspace = true # the root says which\ngiong-redis.workspace = true\n"));
    assert!(dir.read("Cargo.toml").ends_with(&format!(
        "giong = {{ path = '{0}' }}\ngiong-redis = {{ path = '{0}/giong-redis' }}\n",
        giong_at.display()
    )));

    dir.write(
        "Cargo.toml",
        &dir.read("Cargo.toml")
            .replace("[\"api\"]", "[\"api\", \"jobs\", \"tools\"]"),
    );
    member("jobs");
    dir.write(
        "tools/Cargo.toml",
        "[package]\nname = \"tools\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    dir.write("tools/src/lib.rs", "");
    let (code, text) = refused(&root, &["redis"]);
    assert_eq!(code, "GIONG-E5000");
    assert!(text.contains("cd api, or cd jobs"), "{text}");
    let (code, _) = refused(&root.join("tools"), &["redis"]);
    assert_eq!(code, "GIONG-E5039");
    // In the member's directory and below it; the root has the crate now.
    let v = added(&root.join("jobs/src"), &["redis"]);
    assert_eq!(list(&v["changed"]), ["jobs/Cargo.toml"]);
}

/// A member's service gets the variables of the workspace's `.env` too, its
/// own first: an address there is the project's, and no default is put over
/// it, nor another database beside it.
#[test]
fn a_variable_of_the_workspace_is_the_members_too() {
    if !toolchain("a_variable_of_the_workspace_is_the_members_too") {
        return;
    }
    let dir = TempDir::new("add-shared-env");
    let app = project(&dir, "all/api", &["--db", "none"]);
    dir.write(
        "all/Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"api\"]\n",
    );
    for (root, own) in [
        ("mysql://root:hunter2@h/db", ""),
        ("sqlite:data/app.db", "DATABASE_URL=\n"),
    ] {
        dir.write("all/.env", &format!("DATABASE_URL={root}\n"));
        dir.write("all/api/.env", &format!("LISTEN=127.0.0.1:8081\n{own}"));
        let (code, text) = refused(&app, &["postgres"]);
        assert_eq!(code, "GIONG-E5032");
        assert!(
            text.contains("DATABASE_URL in .env (line 1) is a "),
            "{text}"
        );
        // The line can be another member's: the way on is not to take it out.
        assert!(text.contains("api's own in api/.env"), "{text}");
    }
    let shared = "DATABASE_URL=postgres://app:secret@db.local/app\n";
    dir.write("all/.env", shared);
    dir.write("all/.env.example", shared);
    dir.write("all/api/.env", "LISTEN=127.0.0.1:8081\n");
    let v = added(&app, &["postgres"]);
    assert_eq!(list(&v["changed"]), ["api/Cargo.toml"]);
    assert_eq!(dir.read("all/api/.env"), "LISTEN=127.0.0.1:8081\n");
    // What the member says itself comes first here as well.
    dir.write("all/.env", "REDIS_URL=http://cache\n");
    dir.write("all/api/.env", "REDIS_URL=redis://127.0.0.1:1\n");
    added(&app, &["redis"]);
}

/// The workspace's `.env.example` is for every member: the address of another
/// database in it is another member's, and this one's own goes into its own
/// example, whether it has one yet or not.
#[test]
fn another_members_address_in_the_example_is_no_obstacle() {
    if !toolchain("another_members_address_in_the_example_is_no_obstacle") {
        return;
    }
    let dir = TempDir::new("add-shared-example");
    let app = project(&dir, "all/jobs", &["--db", "none"]);
    dir.write(
        "all/Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"jobs\"]\n",
    );
    let shared = "DATABASE_URL=mysql://root@127.0.0.1/api\n";
    dir.write("all/.env.example", shared);
    // Nor does the workspace's `.env` get what is this member's alone.
    dir.write("all/.env", "LISTEN=127.0.0.1:3000\n");
    let v = added(&app, &["postgres", "--dry-run"]);
    assert_eq!(
        list(&v["changed"]),
        ["jobs/Cargo.toml", "jobs/.env.example"]
    );
    dir.write(
        "all/jobs/.env",
        "DATABASE_URL=postgres://app@127.0.0.1/jobs\n",
    );
    let example = "jobs/.env.example";
    let v = added(&app, &["postgres", "--dry-run"]);
    assert_eq!(list(&v["changed"]), ["jobs/Cargo.toml", example]);
    std::fs::remove_file(app.join(".env.example")).unwrap();
    let v = added(&app, &["postgres"]);
    assert_eq!(list(&v["changed"]), ["jobs/Cargo.toml"]);
    assert!(list(&v["created"]).contains(&example), "{v:#}");
    let own = dir.read("all/jobs/.env.example");
    assert!(own.contains("\nDATABASE_URL=postgres://"), "{own}");
    assert_eq!(dir.read("all/.env.example"), shared);
    let again = added(&app, &["postgres"]);
    assert!(list(&again["created"]).is_empty() && list(&again["changed"]).is_empty());
}

/// The example derives serde's traits: a workspace whose serde comes without
/// them gets the feature in the member's line.
#[test]
fn the_workspaces_serde_gets_the_feature_the_example_needs() {
    if !toolchain("the_workspaces_serde_gets_the_feature_the_example_needs") {
        return;
    }
    let dir = TempDir::new("add-serde");
    for (name, shared, want) in [
        (
            "plain",
            "\"1\"",
            "serde = { workspace = true, features = [\"derive\"] }",
        ),
        (
            "derive",
            "{ version = \"1\", features = ['derive', \"rc\"] }",
            "serde = { workspace = true }",
        ),
    ] {
        let app = project(&dir, &format!("{name}/api"), &["--db", "none"]);
        dir.write(
            &format!("{name}/Cargo.toml"),
            &format!(
                "[workspace]\nresolver = \"2\"\nmembers = [\"api\"]\n\n\
                 [workspace.dependencies]\ngiong = {{ path = '{}' }}\nserde = {shared}\n",
                workspace().display()
            ),
        );
        let manifest = std::fs::read_to_string(app.join("Cargo.toml")).unwrap();
        let mut own = String::new();
        for line in manifest.lines().filter(|l| !l.starts_with("serde = ")) {
            let shared = line.starts_with("giong = ");
            own.push_str(if shared {
                "giong = { workspace = true }"
            } else {
                line
            });
            own.push('\n');
        }
        std::fs::write(app.join("Cargo.toml"), own).unwrap();
        added(&app, &["redis"]);
        let manifest = std::fs::read_to_string(app.join("Cargo.toml")).unwrap();
        assert!(manifest.lines().any(|l| l == want), "{name}:\n{manifest}");
    }
}

/// Cargo allows a member beside the workspace's folder: its files are the
/// project's too.
#[test]
fn a_member_outside_the_workspaces_folder_is_written() {
    if !toolchain("a_member_outside_the_workspaces_folder_is_written") {
        return;
    }
    let dir = TempDir::new("add-beside");
    let app = project(&dir, "api", &["--db", "none"]);
    dir.write(
        "all/Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"../api\"]\n",
    );
    let manifest = std::fs::read_to_string(app.join("Cargo.toml")).unwrap();
    let manifest = manifest.replacen("[package]\n", "[package]\nworkspace = \"../all\"\n", 1);
    std::fs::write(app.join("Cargo.toml"), manifest).unwrap();
    let v = added(&app, &["redis"]);
    assert_eq!(list(&v["left_alone"]).len(), 0, "{v:#}");
    assert!(app.join("src/counters.rs").exists());
    assert!(std::fs::read_to_string(app.join("Cargo.toml"))
        .unwrap()
        .contains("\ngiong-redis = "));
}

/// When the last step fails (cargo does not read the project any more), all
/// of it is taken back: every file, and the folder it made.
#[test]
fn a_failed_step_takes_everything_back() {
    if !toolchain("a_failed_step_takes_everything_back") {
        return;
    }
    let dir = TempDir::new("add-back");
    let app = project(&dir, "svc", &["--db", "none"]);
    let tools = dir.join("tools");
    // The first question of giong's is answered, the one after the writes is
    // not.
    let cargo = fake_tool(
        &tools,
        "cargo-once",
        "if [ -f \"$0.asked\" ]; then echo 'error: out of order' >&2; exit 101; fi\n\
         : > \"$0.asked\"\nexec cargo \"$@\"",
        "if exist \"%~f0.asked\" (\r\necho error: out of order 1>&2\r\nexit /b 101\r\n)\r\n\
         type nul > \"%~f0.asked\"\r\ncargo %*",
    );
    let before = snapshot(&app);
    let out = giong(["add", "postgres", "--json"])
        .dir(&app)
        .env("CARGO", &cargo)
        .timeout(Duration::from_secs(120))
        .run();
    let v = out.report("add");
    out.expect_code(2);
    assert_eq!(v["error"]["code"], "GIONG-E5098", "{v:#}");
    let what = v["error"]["message"].as_str().unwrap();
    assert!(what.contains("out of order"), "{what}");
    assert!(what.contains("nothing was changed"), "{what}");
    assert_eq!(snapshot(&app), before);
    assert!(!app.join("migrations").exists());
}

/// `.env` and `Cargo.toml` kept somewhere else and linked: the link stays,
/// and the file it names gets the lines. A link out of the project is not
/// written through.
#[cfg(unix)]
#[test]
fn links_stay_links() {
    use std::os::unix::fs::symlink;
    if !toolchain("links_stay_links") {
        return;
    }
    let dir = TempDir::new("add-links");
    let app = project(&dir, "svc", &["--db", "none"]);
    std::fs::create_dir(app.join("etc")).unwrap();
    std::fs::rename(app.join("Cargo.toml"), app.join("etc/manifest")).unwrap();
    symlink("etc/manifest", app.join("Cargo.toml")).unwrap();
    let out = dir.write("secrets", "A=1\n");
    symlink(&out, app.join(".env")).unwrap();
    let v = added(&app, &["redis"]);
    assert_eq!(list(&v["left_alone"]), [".env"]);
    let why = v["left_alone"][0]["why"].as_str().unwrap();
    assert!(why.contains("REDIS_URL=redis://"), "{why}");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "A=1\n");
    assert_eq!(
        std::fs::read_link(app.join("Cargo.toml")).unwrap(),
        Path::new("etc/manifest")
    );
    assert!(std::fs::read_to_string(app.join("etc/manifest"))
        .unwrap()
        .contains("giong-redis"));

    // `.env` as a link to `.env.example`: one file, which gets the line once.
    let app = project(&dir, "same", &["--db", "none"]);
    symlink(".env.example", app.join(".env")).unwrap();
    let v = added(&app, &["redis"]);
    assert_eq!(list(&v["changed"]), ["Cargo.toml", ".env.example"]);
    let text = std::fs::read_to_string(app.join(".env")).unwrap();
    assert_eq!(text.matches("REDIS_URL=").count(), 1, "{text}");
    assert!(app.join(".env").is_symlink());

    // A password manager can give `.env` as a named pipe: a file in its place
    // would leave the passwords on the disk, and reading one waits for it.
    let app = project(&dir, "pipe", &["--db", "none"]);
    let made = std::process::Command::new("mkfifo")
        .arg(app.join(".env"))
        .status();
    assert!(made.unwrap().success());
    let v = added(&app, &["redis"]);
    assert_eq!(list(&v["left_alone"]), [".env"]);
    assert!(!app.join(".env").is_file());

    // Cargo.toml out of the project: refused, with nothing written.
    let app = project(&dir, "far", &["--db", "none"]);
    std::fs::rename(app.join("Cargo.toml"), dir.join("elsewhere.toml")).unwrap();
    symlink(dir.join("elsewhere.toml"), app.join("Cargo.toml")).unwrap();
    let (code, text) = refused(&app, &["redis"]);
    assert_eq!(code, "GIONG-E5033", "{text}");
}

/// The first migration of a project without the example has no statement yet,
/// and `giong db migrate`, the next command, leaves it for when it has one:
/// recorded empty, the SQL written into it would be refused as a change.
#[cfg(unix)]
#[test]
fn the_first_migration_waits_for_its_sql() {
    if !toolchain("the_first_migration_waits_for_its_sql") {
        return;
    }
    let dir = TempDir::new("add-first");
    let app = project(&dir, "rpc", &["--template", "grpc"]);
    let v = added(&app, &["postgres"]);
    // The build script compiles the .proto: the migrations are not embedded.
    assert_eq!(list(&v["left_alone"]), ["build.rs"]);
    assert_eq!(list(&v["created"]), ["migrations/0001_init.sql"]);
    assert_eq!(v["next"][1], "giong db migrate");
    // A psql that takes every script and finds no records.
    let tools = dir.join("tools");
    fake_tool(&tools, "psql", "cat >> \"$0.log\"", "");
    let migrate = || {
        let out = giong(["db", "migrate", "--json"])
            .dir(&app)
            .env("PATH", path_with(&tools))
            .env("DATABASE_URL", "postgres://postgres:x@127.0.0.1:1/rpc")
            .timeout(Duration::from_secs(60))
            .run();
        let v = out.report("db");
        out.expect_code(0);
        v["data"]["applied"].clone()
    };
    assert_eq!(migrate(), giong_json::json!([]));
    let init = app.join("migrations/0001_init.sql");
    let text = std::fs::read_to_string(&init).unwrap();
    std::fs::write(&init, text + "CREATE TABLE orders (id bigint);\n").unwrap();
    assert_eq!(migrate(), giong_json::json!(["0001_init.sql"]));
    let log = std::fs::read_to_string(tools.join("psql.log")).unwrap();
    assert_eq!(log.matches("CREATE TABLE orders").count(), 1, "{log}");
}

/// The printed lines fit: with each at the place it names and nothing else
/// done, a project of `giong new` is formatted, clean for clippy with its
/// tests, and passes the tests it had. The other templates get what is true
/// for any project, and still build.
#[test]
fn a_project_with_the_printed_lines_builds() {
    if !slow_enabled("a_project_with_the_printed_lines_builds") {
        return;
    }
    let dir = TempDir::new("add-builds");
    // One target directory: the crates are built once.
    let target = dir.join("target");
    let run = |app: &Path, args: &[&str]| {
        let out = cargo()
            .args(args)
            .current_dir(app)
            .env("CARGO_TARGET_DIR", &target)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "cargo {args:?} in {}:\n{}\n{}",
            app.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let clippy = ["clippy", "--all-targets", "--", "-D", "warnings"];
    for (name, made, stores) in [
        ("svc-pg", &["--db", "none"][..], &["postgres", "redis"][..]),
        ("svc-my", &["--db", "none", "--tls"], &["mysql"]),
        ("svc-red", &["--db", "none"], &["redis"]),
        ("svc-lite", &[], &["redis"]),
    ] {
        let app = project(&dir, name, made);
        for store in stores {
            let v = added(&app, &[store]);
            assert_eq!(put_lines(&app, &v), 0, "{name}: a place in words: {v:#}");
            run(&app, &["fmt", "--", "--check"]);
            run(&app, &clippy);
        }
        run(&app, &["test"]);
    }
    // Not asked of rustfmt: under other names the `use` lines sort otherwise.
    let app = project(&dir, "svc-as", &["--db", "none"]);
    with_other_names(&app);
    let v = added(&app, &["postgres"]);
    assert_eq!(put_lines(&app, &v), 0, "{v:#}");
    run(&app, &clippy);
    for (name, template, store) in [
        ("jobs", "worker", "postgres"),
        ("rpc", "grpc", "mysql"),
        ("rpc-red", "grpc", "redis"),
    ] {
        let app = project(&dir, name, &["--template", template]);
        let v = added(&app, &[store]);
        // The pool is the one line whose place depends on the code.
        assert_eq!(put_lines(&app, &v), 1, "{name}: {v:#}");
        run(&app, &["check", "--all-targets"]);
    }
}
