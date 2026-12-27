//! `giong db` against real databases in Docker or Podman: up, new, migrate,
//! the refusals (a changed file, a failing file rolled back), the lock
//! migrate shares with the services, reset, down.
//! Skipped, with a message, where no container runtime answers;
//! `GIONG_DB_REQUIRED=1` turns the skip into a failure. The tests of SQLite
//! need neither a container nor the `sqlite3` shell; those with SQLite's own
//! connections are skipped, with a message, without python3 and its `sqlite3`
//! module.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use giong_json::Value;

fn runtime() -> Option<String> {
    let candidates = match std::env::var("GIONG_CONTAINER_RUNTIME") {
        Ok(r) if !r.is_empty() => vec![r],
        _ => vec!["docker".to_string(), "podman".to_string()],
    };
    candidates.into_iter().find(|c| linux_containers(c))
}

/// Whether `rt` answers and runs Linux containers: Docker on a Windows
/// runner answers in Windows-container mode, where no Linux image pulls.
fn linux_containers(rt: &str) -> bool {
    let os = Command::new(rt)
        .args(["info", "--format", "{{.OSType}}"])
        .output();
    match os {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim() == "linux",
        // Podman has no OSType field, and runs only Linux containers.
        _ => Command::new(rt)
            .args(["info", "--format", "{{.ServerVersion}}"])
            .output()
            .is_ok_and(|o| o.status.success()),
    }
}

fn skip() -> bool {
    if runtime().is_some() {
        return false;
    }
    assert!(
        std::env::var("GIONG_DB_REQUIRED").is_err(),
        "GIONG_DB_REQUIRED is set and neither Docker nor Podman runs Linux containers"
    );
    eprintln!("skipped: neither Docker nor Podman runs Linux containers");
    true
}

/// A container runtime that is not installed. An empty `PATH` alone hides none
/// on Windows, which looks in its system directory whatever `PATH` says: there
/// GitHub's runners have their `docker.exe`.
const NO_RUNTIME: &str = "giong-test-no-runtime";

/// A project directory with a unique package name, cleaned up (database
/// included) when dropped.
struct Project {
    dir: PathBuf,
}

impl Project {
    fn new(tag: &str, deps: &str) -> Project {
        let name = format!("giongclitest-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(&name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[dependencies]\n{deps}"),
        )
        .unwrap();
        std::fs::write(dir.join(".env.example"), "PORT=8080\nDATABASE_URL=\n").unwrap();
        Project { dir }
    }

    fn giong(&self, args: &[&str]) -> (i32, Value) {
        self.giong_with_path(args, std::env::var_os("PATH").as_deref())
    }

    /// With another `PATH`: `Some("")` finds no `sqlite3` and, by
    /// [`NO_RUNTIME`], no container runtime.
    fn giong_with_path(&self, args: &[&str], path: Option<&OsStr>) -> (i32, Value) {
        let mut giong = Command::new(env!("CARGO_BIN_EXE_giong"));
        giong
            .args(args)
            .arg("--json")
            .current_dir(&self.dir)
            .env("PATH", path.unwrap_or_default())
            .env_remove("DATABASE_URL")
            .env_remove("REDIS_URL");
        if path.is_some_and(OsStr::is_empty) {
            giong.env("GIONG_CONTAINER_RUNTIME", NO_RUNTIME);
        }
        let out = giong.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let v = giong_json::parse(&text).unwrap_or_else(|e| {
            panic!(
                "not JSON ({e}): {text}\n{}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap_or(-1), v)
    }

    fn write(&self, rel: &str, text: &str) {
        let p = self.dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn append(&self, rel: &str, text: &str) {
        let old = std::fs::read_to_string(self.dir.join(rel)).unwrap();
        self.write(rel, &(old + text));
    }

    fn env(&self, key: &str) -> Option<String> {
        let text = std::fs::read_to_string(self.dir.join(".env")).ok()?;
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")).map(str::to_string))
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_giong"))
            .args(["db", "down", "--volumes"])
            .current_dir(&self.dir)
            .output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn finding_codes(r: &Value) -> Vec<String> {
    r["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["code"].as_str().unwrap().to_string())
        .collect()
}

fn psql_in(p: &Project, sql: &str) -> String {
    let state: Value =
        giong_json::parse(&std::fs::read_to_string(p.dir.join(".giong/db.json")).unwrap()).unwrap();
    let s = &state["postgres"];
    let out = Command::new(s["runtime"].as_str().unwrap())
        .args(["exec", "-e"])
        .arg(format!("PGPASSWORD={}", s["password"].as_str().unwrap()))
        .arg(s["container"].as_str().unwrap())
        .args(["psql", "-At", "-h", "127.0.0.1", "-U", "giong", "-d"])
        .arg(s["database"].as_str().unwrap())
        .args(["-c", sql])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Starts a client session in the database container of `engine`
/// ("postgres" or "mysql") that runs `sql` from its standard input.
fn session_in(p: &Project, engine: &str, sql: &str) -> Child {
    let state: Value =
        giong_json::parse(&std::fs::read_to_string(p.dir.join(".giong/db.json")).unwrap()).unwrap();
    let s = &state[engine];
    let password = s["password"].as_str().unwrap();
    let mut cmd = Command::new(s["runtime"].as_str().unwrap());
    cmd.args(["exec", "-i"]);
    if engine == "postgres" {
        cmd.arg("-e").arg(format!("PGPASSWORD={password}"));
        cmd.arg(s["container"].as_str().unwrap());
        cmd.args([
            "psql",
            "-X",
            "-q",
            "-v",
            "ON_ERROR_STOP=1",
            "-At",
            "-h",
            "127.0.0.1",
        ]);
        cmd.args(["-U", s["user"].as_str().unwrap(), "-d"]);
    } else {
        cmd.arg("-e").arg(format!("MYSQL_PWD={password}"));
        cmd.arg(s["container"].as_str().unwrap());
        cmd.args(["mysql", "-h127.0.0.1", "-N", "-B"]);
        cmd.arg(format!("-u{}", s["user"].as_str().unwrap()));
    }
    cmd.arg(s["database"].as_str().unwrap());
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(sql.as_bytes())
        .unwrap();
    child
}

/// Runs `sql` in a session of its own and gives its rows.
fn query_in(p: &Project, engine: &str, sql: &str) -> String {
    let out = session_in(p, engine, sql).wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{sql}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `giong db migrate` waits for the lock a starting service holds, and
/// does not apply again a file that service applied meanwhile: a session
/// stands in for the service, holding the lock while it records
/// 0002_second.sql in a transaction it commits after migrate read the
/// records, then letting the lock go when it ends.
fn migrate_waits_for_the_services_lock(engine: &str, deps: &str) {
    let p = Project::new(&format!("lock{}", &engine[..2]), deps);
    let (s, r) = p.giong(&["db", "up"]);
    assert_eq!(s, 0, "{r}");
    let (s, r) = p.giong(&["db", "migrate"]);
    assert_eq!(s, 0, "{r}");
    p.write(
        "migrations/0001_first.sql",
        "CREATE TABLE first (id int);\n",
    );
    p.write(
        "migrations/0002_second.sql",
        "CREATE TABLE second (id int);\n",
    );
    const HELD: Duration = Duration::from_secs(4);
    let (take, held, sleep) = if engine == "postgres" {
        (
            // giong db migrate and the services' lock_key("giong_migrations").
            "SELECT pg_advisory_lock(-6318223761231263941);",
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND granted;",
            format!("SELECT pg_sleep({});", HELD.as_secs()),
        )
    } else {
        (
            "DO GET_LOCK(LEFT(CONCAT('giong_migrations', '.', DATABASE()), 64), 10);",
            "SELECT IS_USED_LOCK(LEFT(CONCAT('giong_migrations', '.', DATABASE()), 64)) IS NOT NULL;",
            format!("DO SLEEP({});", HELD.as_secs()),
        )
    };
    // MySQL commits the CREATE TABLE at once; the record waits in the
    // transaction, unseen by migrate's first read, until the sleep ends.
    let service = session_in(
        &p,
        engine,
        &format!(
            "{take}\nCREATE TABLE second (id int);\nBEGIN;\nINSERT INTO giong_migrations \
             (version, name, checksum) VALUES (2, 'second', '{}');\n{sleep}\nCOMMIT;\n",
            "0".repeat(64)
        ),
    );
    let waited = Instant::now();
    while query_in(&p, engine, held) != "1" {
        assert!(
            waited.elapsed() < Duration::from_secs(30),
            "the stand-in never took the lock"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let started = Instant::now();
    let (s, r) = p.giong(&["db", "migrate"]);
    let took = started.elapsed();
    let out = service.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(s, 0, "{r}");
    assert_eq!(
        r["data"]["applied"],
        giong_json::json!(["0001_first.sql"]),
        "{r}"
    );
    assert_eq!(r["data"]["already_applied"], 1, "{r}");
    // It waited for the lock: the stand-in held it for HELD after
    // migrate started, less the time its own query took to be seen.
    assert!(
        took >= HELD / 2,
        "migrate did not wait for the lock: {took:?} {r}"
    );
    let rows = query_in(
        &p,
        engine,
        "SELECT version FROM giong_migrations ORDER BY version;",
    );
    assert_eq!(rows.split_whitespace().collect::<Vec<_>>(), ["1", "2"]);
}

#[test]
fn postgres_migrate_waits_for_the_services_lock() {
    if skip() {
        return;
    }
    migrate_waits_for_the_services_lock("postgres", "giong-postgres = \"1.5\"\n");
}

#[test]
fn mysql_migrate_waits_for_the_services_lock() {
    if skip() {
        return;
    }
    migrate_waits_for_the_services_lock("mysql", "giong-mysql = \"1.5\"\n");
}

fn exists(p: &Path) -> bool {
    p.exists()
}

/// A port that is there again after `giong db down`, when nobody holds it.
/// The other tests take an engine's own port when it is free, 5432 for one,
/// or one that the system gives (#1251).
fn port_of_its_own() -> String {
    let first = 9_000 + (std::process::id() % 900) as u16;
    let free = |port: &u16| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok();
    let port = (first..10_000).find(free).expect("a free port below 10000");
    port.to_string()
}

#[test]
fn postgres_from_up_to_down() {
    if skip() {
        return;
    }
    let p = Project::new("pg", "giong-postgres = \"1.5\"\n");
    let port = port_of_its_own();
    let (s, r) = p.giong(&["db", "up", "--port", &port]);
    assert_eq!(s, 0, "{r}");
    let url = p.env("DATABASE_URL").expect("DATABASE_URL in .env");
    assert!(url.starts_with("postgres://giong:"), "{url}");
    assert!(url.contains(&format!("@127.0.0.1:{port}/")), "{url}");
    // .env kept the other key and is ignored by git, as is .giong/.
    assert_eq!(p.env("PORT").as_deref(), Some("8080"));
    let ignore = std::fs::read_to_string(p.dir.join(".gitignore")).unwrap();
    assert!(
        ignore.contains(".env") && ignore.contains(".giong/"),
        "{ignore}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(p.dir.join(".giong/db.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "db.json holds a password: {mode:o}");
    }
    // Up again reuses it.
    let (s, r) = p.giong(&["db", "up"]);
    assert_eq!(s, 0, "{r}");
    assert_eq!(r["data"]["databases"][0]["action"], "already running");
    assert_eq!(p.env("DATABASE_URL").unwrap(), url);

    let (s, r) = p.giong(&["db", "new", "Create Users"]);
    assert_eq!(
        (s, r["data"]["file"].as_str()),
        (0, Some("migrations/0001_create_users.sql"))
    );
    p.append(
        "migrations/0001_create_users.sql",
        "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL);\n\
         INSERT INTO users (name) VALUES ('semi;colon');\n",
    );
    let (_, r) = p.giong(&["db", "new", "add_email"]);
    assert_eq!(r["data"]["version"], 2);
    p.append(
        "migrations/0002_add_email.sql",
        "ALTER TABLE users ADD COLUMN email TEXT;\n",
    );

    let (s, r) = p.giong(&["db", "status"]);
    assert_eq!(s, 0, "{r}");
    assert_eq!(r["data"]["pending"].as_array().unwrap().len(), 2);
    let (s, r) = p.giong(&["db", "migrate"]);
    assert_eq!(s, 0, "{r}");
    assert_eq!(r["data"]["applied"].as_array().unwrap().len(), 2);
    assert_eq!(psql_in(&p, "SELECT name FROM users"), "semi;colon");
    let (s, r) = p.giong(&["db", "migrate"]);
    assert_eq!((s, r["data"]["applied"].as_array().unwrap().len()), (0, 0));

    // A changed applied file: nothing runs, coded error, exit 1.
    p.append("migrations/0002_add_email.sql", "-- edited\n");
    p.write("migrations/0003_more.sql", "CREATE TABLE more (x int);\n");
    let (s, r) = p.giong(&["db", "migrate"]);
    assert_eq!(s, 1, "{r}");
    assert!(
        finding_codes(&r).contains(&"GIONG-E5043".to_string()),
        "{r}"
    );
    assert_eq!(psql_in(&p, "SELECT to_regclass('more') IS NULL"), "t");
    let text = std::fs::read_to_string(p.dir.join("migrations/0002_add_email.sql")).unwrap();
    p.write(
        "migrations/0002_add_email.sql",
        text.trim_end_matches("-- edited\n"),
    );

    // A failing file is rolled back whole and points at its line.
    p.write(
        "migrations/0003_more.sql",
        "CREATE TABLE more (x int);\nSELECT * FROM missing_table;\n",
    );
    let (s, r) = p.giong(&["db", "migrate"]);
    assert_eq!(s, 1, "{r}");
    let f = &r["findings"][0];
    assert_eq!(f["code"], "GIONG-E5044", "{r}");
    assert_eq!(f["file"], "migrations/0003_more.sql");
    assert_eq!(f["line"], 2, "{r}");
    assert_eq!(psql_in(&p, "SELECT to_regclass('more') IS NULL"), "t");

    // A no-transaction file.
    p.write(
        "migrations/0003_more.sql",
        "-- giong:no-transaction\nCREATE INDEX CONCURRENTLY users_name ON users (name);\n",
    );
    let (s, r) = p.giong(&["db", "migrate"]);
    assert_eq!(s, 0, "{r}");

    // Reset needs --yes, then starts over from the files.
    let (s, r) = p.giong(&["db", "reset"]);
    assert_eq!((s, r["error"]["code"].as_str()), (2, Some("GIONG-E5000")));
    psql_in(&p, "INSERT INTO users (name) VALUES ('extra')");
    let (s, r) = p.giong(&["db", "reset", "--yes"]);
    assert_eq!(s, 0, "{r}");
    assert_eq!(psql_in(&p, "SELECT count(*) FROM users"), "1");
    assert_eq!(psql_in(&p, "SELECT count(*) FROM giong_migrations"), "3");

    // Down keeps the data, and the credentials with it: up brings both back.
    let (s, r) = p.giong(&["db", "down"]);
    assert_eq!(s, 0, "{r}");
    let (_, r) = p.giong(&["db", "status"]);
    assert_eq!(r["data"]["databases"][0]["state"], "removed", "{r}");
    let (s, r) = p.giong(&["db", "up"]);
    assert_eq!(s, 0, "{r}");
    assert_eq!(r["data"]["databases"][0]["action"], "created");
    assert_eq!(p.env("DATABASE_URL").unwrap(), url);
    assert_eq!(psql_in(&p, "SELECT count(*) FROM users"), "1");
    // Data whose password was lost is refused, not silently broken.
    std::fs::remove_file(p.dir.join(".giong/db.json")).unwrap();
    let (s, r) = p.giong(&["db", "down"]);
    assert_eq!(s, 0, "{r}");
    let (s, r) = p.giong(&["db", "up"]);
    assert_eq!(
        (s, r["error"]["code"].as_str()),
        (2, Some("GIONG-E5049")),
        "{r}"
    );
    let (s, r) = p.giong(&["db", "down", "--volumes"]);
    assert_eq!(s, 0, "{r}");
    assert!(
        !r["data"]["volumes_removed"].as_array().unwrap().is_empty(),
        "{r}"
    );
    assert!(!exists(&p.dir.join(".giong/db.json")));
    let (s, r) = p.giong(&["db", "up"]);
    assert_eq!(s, 0, "{r}");
}

#[test]
fn redis_up_writes_redis_url() {
    if skip() {
        return;
    }
    let p = Project::new("redis", "giong-redis = \"1.5\"\n");
    let (s, r) = p.giong(&["db", "up"]);
    assert_eq!(s, 0, "{r}");
    assert!(p
        .env("REDIS_URL")
        .unwrap()
        .starts_with("redis://127.0.0.1:"));
    // Migrations are for SQL databases.
    let (s, r) = p.giong(&["db", "migrate"]);
    assert_eq!(s, 2, "{r}");
    // The container is named after this checkout, and without
    // .giong/db.json its password is unknown: refused, not guessed.
    let state = std::fs::read_to_string(p.dir.join(".giong/db.json")).unwrap();
    let name = format!("giong-giongclitest-redis-{}-redis-", std::process::id());
    assert!(state.contains(&name), "{state}");
    // Recorded for giong dev status and stop.
    let procs = std::fs::read_to_string(p.dir.join(".giong/processes.json")).unwrap();
    assert!(
        procs.contains(&name) && procs.contains("\"giong db up\""),
        "{procs}"
    );
    std::fs::remove_file(p.dir.join(".giong/db.json")).unwrap();
    let (s, r) = p.giong(&["db", "up"]);
    assert_ne!(s, 0, "{r}");
    assert_eq!(r["error"]["code"].as_str(), Some("GIONG-E5049"), "{r}");
    // down finds it by its label; up then starts a fresh one.
    let (s, r) = p.giong(&["db", "down", "--volumes"]);
    assert_eq!(s, 0, "{r}");
    let procs = std::fs::read_to_string(p.dir.join(".giong/processes.json")).unwrap();
    assert!(!procs.contains(&name), "{procs}");
    let (s, r) = p.giong(&["db", "up"]);
    assert_eq!(s, 0, "{r}");
}

/// The files of `data/` with their contents, sorted.
fn data_files(p: &Project) -> Vec<(String, String)> {
    let mut files: Vec<_> = std::fs::read_dir(p.dir.join("data"))
        .unwrap()
        .flatten()
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read_to_string(e.path()).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

/// Without the `sqlite3` shell a changed migration was a dead end: the
/// service refused to start and named `giong db reset --yes`, which failed
/// too. It moves the file aside itself now, and deletes nothing.
#[test]
fn a_sqlite_file_is_reset_without_the_sqlite3_shell() {
    let p = Project::new("sqlitereset", "rusqlite = \"0.43\"\n");
    p.write(".env", "DATABASE_URL=sqlite:data/app.db\n");
    p.write("migrations/0001_init.sql", "CREATE TABLE t (a INTEGER);\n");
    p.write("src/migrations.rs", "// records them in giong_migrations\n");
    p.write("data/app.db", "SQLite format 3\0rows");
    p.write("data/app.db-wal", "wal");
    p.write("data/app.db-shm", "shm");
    let reset = || p.giong_with_path(&["db", "reset", "--yes"], Some("".as_ref()));

    let (code, v) = reset();
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["moved"]["from"], "data/app.db", "{v}");
    let to = v["data"]["moved"]["to"].as_str().unwrap();
    let name = to.strip_prefix("data/").unwrap().to_string();
    // Begins and ends as the database does: what keeps app.db out of git, or
    // giong dev from building for it, does so for this one.
    assert!(name.starts_with("app.db-before-reset-2"), "{name}");
    assert!(name.ends_with("Z.db"), "{name}");
    assert_eq!(
        data_files(&p),
        [
            ("app.db".to_string(), String::new()),
            (name.clone(), "SQLite format 3\0rows".to_string()),
            (format!("{name}-shm"), "shm".to_string()),
            (format!("{name}-wal"), "wal".to_string()),
        ]
    );
    // Again, before anything was written: nothing to move, no error.
    let (code, v) = reset();
    assert_eq!(code, 0, "{v}");
    assert!(v["data"]["moved"].is_null(), "{v}");
    assert_eq!(data_files(&p).len(), 4);

    // A service that does not apply the files itself has no tables now, and
    // is told so.
    std::fs::remove_file(p.dir.join("src/migrations.rs")).unwrap();
    p.write("data/app.db", "SQLite format 3\0rows");
    let (code, v) = reset();
    assert_eq!(code, 1, "{v}");
    assert_eq!(finding_codes(&v), ["GIONG-E5046"]);
    assert!(v["data"]["moved"]["to"].is_string(), "{v}");
}

/// A reset that cannot go through is refused before anything changes: the file
/// was moved first, and the answer then named only what was wrong, so the rows
/// were gone without a word about where they went.
#[test]
fn a_reset_that_is_refused_leaves_the_file_where_it_is() {
    let p = Project::new("sqliterefused", "rusqlite = \"0.43\"\n");
    p.write(".env", "DATABASE_URL=sqlite:data/app.db\n");
    p.write("data/app.db", "SQLite format 3\0rows");
    let refused = |args: &[&str], code: &str| {
        let (status, v) = p.giong_with_path(args, Some("".as_ref()));
        assert_eq!(status, 2, "{v}");
        assert_eq!(v["error"]["code"], code, "{v}");
        let there = ("app.db".to_string(), "SQLite format 3\0rows".to_string());
        assert_eq!(data_files(&p), [there], "{v}");
    };
    refused(&["db", "reset", "--yes", "app"], "GIONG-E5000");
    p.write("migrations/init.sql", "");
    refused(&["db", "reset", "--yes"], "GIONG-E5045");
    std::fs::remove_dir_all(p.dir.join("migrations")).unwrap();

    // A Redis that giong db up started, and no runtime to reach it. Its
    // container has the name that giong gives this checkout's, which the
    // refusal of another name says.
    let entry = |name: &str| {
        let fields =
            "\"image\":\"redis:8\",\"port\":1,\"user\":\"\",\"password\":\"\",\"database\":\"\"";
        p.write(
            ".giong/db.json",
            &format!(
                "{{\"redis\":{{\"runtime\":\"{NO_RUNTIME}\",\"container\":\"{name}\",\"volume\":\"{name}-data\",{fields}}}}}"
            ),
        );
    };
    entry("another");
    let (_, v) = p.giong_with_path(&["db", "status"], Some("".as_ref()));
    let title = v["findings"][0]["title"].as_str().unwrap();
    let name = title.rsplit_once('(').unwrap().1.trim_end_matches(')');
    entry(name);
    refused(&["db", "reset", "--yes"], "GIONG-E5046");
}

/// What fails once the file is moved is a finding of the report that says
/// where it went, not an answer without it.
#[cfg(unix)]
#[test]
fn a_reset_that_fails_later_still_says_where_the_file_went() {
    let p = Project::new("sqlitelate", "rusqlite = \"0.43\"\n");
    p.write(".env", "DATABASE_URL=sqlite:data/app.db\n");
    p.write("data/app.db", "SQLite format 3\0rows");
    // A sqlite3 that cannot make the new file.
    let fails = ["/bin/false", "/usr/bin/false"]
        .into_iter()
        .find(|f| Path::new(f).exists())
        .unwrap();
    std::fs::create_dir(p.dir.join("bin")).unwrap();
    std::os::unix::fs::symlink(fails, p.dir.join("bin/sqlite3")).unwrap();
    let (code, v) = p.giong_with_path(
        &["db", "reset", "--yes"],
        Some(p.dir.join("bin").as_os_str()),
    );
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["findings"][0]["severity"], "error", "{v}");
    let to = v["data"]["moved"]["to"].as_str().unwrap();
    let moved = std::fs::read_to_string(p.dir.join(to)).unwrap();
    assert_eq!(moved, "SQLite format 3\0rows");
}

/// `DATABASE_URL` can name any file. One outside the project, or one that is
/// no database, is left alone.
#[test]
fn a_reset_moves_only_a_sqlite_database_of_the_project() {
    let p = Project::new("sqliteguard", "rusqlite = \"0.43\"\n");
    let outside = p.dir.with_extension("outside.db");
    std::fs::write(&outside, "SQLite format 3\0").unwrap();
    for (url, code) in [
        (format!("sqlite:{}", outside.display()), "GIONG-E5048"),
        ("sqlite:Cargo.toml".to_string(), "GIONG-E5042"),
        ("sqlite:src".to_string(), "GIONG-E5042"),
    ] {
        p.write(".env", &format!("DATABASE_URL={url}\n"));
        let (status, v) = p.giong(&["db", "reset", "--yes"]);
        assert_eq!(status, 2, "{url}: {v}");
        assert_eq!(v["error"]["code"], code, "{url}: {v}");
    }
    assert!(outside.is_file());
    assert!(p.dir.join("Cargo.toml").is_file());
    assert!(p.dir.join("src").is_dir());
    std::fs::remove_file(&outside).unwrap();
}

/// A link in the project to a database outside it is one outside it.
#[cfg(unix)]
#[test]
fn a_reset_does_not_follow_a_link_out_of_the_project() {
    let p = Project::new("sqlitelink", "rusqlite = \"0.43\"\n");
    let outside = p.dir.with_extension("outside");
    let _ = std::fs::remove_dir_all(&outside);
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("app.db"), "SQLite format 3\0rows").unwrap();
    std::fs::create_dir(p.dir.join("data")).unwrap();
    std::os::unix::fs::symlink(outside.join("app.db"), p.dir.join("data/app.db")).unwrap();
    std::os::unix::fs::symlink(&outside, p.dir.join("linked")).unwrap();
    for file in ["data/app.db", "linked/app.db"] {
        p.write(".env", &format!("DATABASE_URL=sqlite:{file}\n"));
        let (status, v) = p.giong(&["db", "reset", "--yes"]);
        assert_eq!(status, 2, "{file}: {v}");
        assert_eq!(v["error"]["code"], "GIONG-E5048", "{file}: {v}");
    }
    let left = std::fs::read_to_string(outside.join("app.db")).unwrap();
    assert_eq!(left, "SQLite format 3\0rows");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    std::fs::remove_dir_all(&outside).unwrap();
}

/// Python with its `sqlite3` module, to test against SQLite itself.
fn python() -> Option<&'static str> {
    let found = ["python3", "python"].into_iter().find(|p| {
        Command::new(p)
            .args(["-c", "import sqlite3"])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    });
    if found.is_none() {
        eprintln!("skipped: no python3 with its sqlite3 module");
    }
    found
}

/// A project on SQLite whose service applies its migrations itself, so that a
/// reset needs nothing else.
fn sqlite_project(tag: &str) -> Project {
    let p = Project::new(tag, "rusqlite = \"0.43\"\n");
    p.write(".env", "DATABASE_URL=sqlite:data/app.db\n");
    p.write("src/migrations.rs", "// records them in giong_migrations\n");
    std::fs::create_dir(p.dir.join("data")).unwrap();
    p
}

/// Runs the SQL of each line it reads on the connection named before it, which
/// stays open as a service's do, and prints the rows or the error.
const CONNECTIONS: &str = r#"
import sqlite3, sys
connections = {}
for line in sys.stdin:
    name, sql = line.split(maxsplit=1)
    if name not in connections:
        connections[name] = sqlite3.connect("data/app.db", isolation_level=None)
    try:
        print(*(r[0] for r in connections[name].execute(sql).fetchall()), flush=True)
    except sqlite3.Error as e:
        print(e, flush=True)
"#;

struct Connections {
    python: Child,
    said: std::io::Lines<std::io::BufReader<std::process::ChildStdout>>,
}

impl Connections {
    fn new(python: &str, p: &Project) -> Connections {
        use std::io::BufRead;
        let mut python = Command::new(python)
            .args(["-c", CONNECTIONS])
            .current_dir(&p.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let said = std::io::BufReader::new(python.stdout.take().unwrap()).lines();
        Connections { python, said }
    }

    fn sql(&mut self, connection: &str, sql: &str) -> String {
        use std::io::Write;
        writeln!(self.python.stdin.as_mut().unwrap(), "{connection} {sql}").unwrap();
        self.said.next().unwrap().unwrap()
    }
}

impl Drop for Connections {
    fn drop(&mut self) {
        let _ = self.python.kill();
        let _ = self.python.wait();
    }
}

/// For each database in `data/`: its name, whether SQLite finds it whole, and
/// the values of `t`.
fn databases(python: &str, p: &Project) -> Vec<(String, String, Vec<String>)> {
    let script = r#"
import glob, os, sqlite3
for f in sorted(glob.glob("data/*.db")):
    c = sqlite3.connect(f)
    try:
        whole = c.execute("pragma integrity_check").fetchall()[0][0]
        made = c.execute("select count(*) from sqlite_master where name = 't'").fetchall()[0][0]
        rows = [str(r[0]) for r in c.execute("select * from t")] if made else []
    except sqlite3.Error as e:
        whole, rows = str(e), []
    print(os.path.basename(f), whole, " ".join(rows), sep="\t")
"#;
    let out = Command::new(python)
        .args(["-c", script])
        .current_dir(&p.dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| {
            let mut fields = l.split('\t').map(str::to_string);
            let (name, whole) = (fields.next().unwrap(), fields.next().unwrap());
            let rows = fields.next().unwrap();
            let rows = rows.split_whitespace().map(str::to_string).collect();
            (name, whole, rows)
        })
        .collect()
}

/// `n` rows of `t`, each with `bytes` bytes.
fn insert(n: u32, bytes: u32) -> String {
    format!(
        "with recursive r(i) as (select 1 union all select i + 1 from r where i < {n}) \
         insert into t select printf('%0{bytes}d', i) from r"
    )
}

/// A connection from before the reset goes on: SQLite finds the journal of a
/// database by its name, so on a file that was renamed it rolled the journal
/// of the new database back, and the 1,000 rows that the reset said it kept
/// were gone.
#[test]
fn a_connection_from_before_the_reset_leaves_the_kept_rows_alone() {
    let Some(python) = python() else { return };
    let p = sqlite_project("sqliteold");
    let mut c = Connections::new(python, &p);
    assert_eq!(c.sql("old", "create table t(a)"), "");
    assert_eq!(c.sql("old", &insert(1000, 4)), "");
    let (status, v) = p.giong_with_path(&["db", "reset", "--yes"], Some("".as_ref()));
    if cfg!(windows) {
        // Any program that has the file open keeps it.
        assert_eq!(v["error"]["code"], "GIONG-E5033", "{v}");
        return;
    }
    assert_eq!(status, 0, "{v}");
    // More than the cache holds: the journal is on the disk before the commit.
    assert_eq!(c.sql("new", "pragma cache_size = 2"), "");
    assert_eq!(c.sql("new", "begin immediate"), "");
    assert_eq!(c.sql("new", "create table t(a)"), "");
    assert_eq!(c.sql("new", &insert(200, 500)), "");
    let read = c.sql("old", "select count(*) from t");
    let commit = c.sql("new", "commit");
    drop(c);
    let after = databases(python, &p);
    let rows: Vec<_> = after
        .iter()
        .map(|(_, whole, rows)| (whole.as_str(), rows.len()))
        .collect();
    assert_eq!(rows, [("ok", 200), ("ok", 1000)], "{read}, {commit}");
}

/// A connection takes the pages it remembers for the database's as long as the
/// counter of its changes stands where it was. In a new file the counter came
/// to stand there again, after as many changes as before the reset: the
/// connection saw the old rows, and wrote them over the new ones.
#[cfg(unix)]
#[test]
fn a_connection_that_slept_through_the_reset_sees_the_new_rows() {
    let Some(python) = python() else { return };
    let p = sqlite_project("sqliteslept");
    let mut c = Connections::new(python, &p);
    c.sql("old", "create table t(a)");
    c.sql("old", "insert into t values('before')");
    let (status, v) = p.giong_with_path(&["db", "reset", "--yes"], Some("".as_ref()));
    assert_eq!(status, 0, "{v}");
    c.sql("new", "create table t(a)");
    c.sql("new", "insert into t values('after')");
    assert_eq!(c.sql("old", "select a from t"), "after");
    assert_eq!(c.sql("old", "insert into t values('last')"), "");
    drop(c);
    let after = databases(python, &p);
    assert_eq!((after[0].1.as_str(), after[0].2.len()), ("ok", 2));
    assert_eq!(
        (after[1].1.as_str(), &after[1].2[..]),
        ("ok", &["before".to_string()][..])
    );
}

/// In WAL mode a database belongs to those who have it open, `-wal` and all.
/// Without a giong dev that can stop them the reset is refused, before
/// anything has changed.
#[test]
fn a_database_that_a_program_has_open_is_not_moved() {
    let Some(python) = python() else { return };
    let p = sqlite_project("sqliteopen");
    let mut c = Connections::new(python, &p);
    // What the emptied database takes over from the old one.
    c.sql("old", "pragma page_size = 65536");
    c.sql("old", "pragma auto_vacuum = 2");
    c.sql("old", "pragma encoding = 'UTF-16le'");
    assert_eq!(c.sql("old", "pragma journal_mode = wal"), "wal");
    assert_eq!(c.sql("old", "create table t(a)"), "");
    assert_eq!(c.sql("old", &insert(1000, 4)), "");
    let reset = || p.giong_with_path(&["db", "reset", "--yes"], Some("".as_ref()));
    let (status, v) = reset();
    assert_eq!(status, 2, "{v}");
    assert_eq!(v["error"]["code"], "GIONG-E5033", "{v}");
    let fix = v["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("giong dev stop"), "{fix}");
    // Killed: its rows are only in the -wal.
    assert_eq!(c.sql("old", "select count(*) from t"), "1000");
    drop(c);
    let names = || -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(p.dir.join("data"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    assert_eq!(names(), ["app.db", "app.db-shm", "app.db-wal"]);
    let (status, v) = reset();
    assert_eq!(status, 0, "{v}");
    assert_eq!(names().len(), 4, "{:?}", names());
    let after = databases(python, &p);
    assert_eq!((after[0].1.as_str(), after[0].2.len()), ("ok", 0));
    assert_eq!((after[1].1.as_str(), after[1].2.len()), ("ok", 1000));
}

/// Inserts rows, each on a connection of its own, and prints the key of each
/// one that SQLite took, until the file `stop` is there. With `kept`, the
/// first connection stays open, reads, and inserts every other row. Between
/// two rows it sleeps for `pause` seconds at most.
const WRITER: &str = r#"
import os, random, sqlite3, sys, time
name, mode, kept, pause = sys.argv[1], sys.argv[2], sys.argv[3] == "true", float(sys.argv[4])
old, n = None, 0
while not os.path.exists("stop"):
    n += 1
    try:
        if old:
            old.execute("select count(*) from t").fetchall()
    except sqlite3.Error:
        pass
    try:
        c = old if n % 2 else None
        if not c:
            c = sqlite3.connect("data/app.db", timeout=5, isolation_level=None)
            c.execute("pragma journal_mode=" + mode)
        c.execute("create table if not exists t(k text primary key)")
        c.execute("insert into t values(?)", (f"{name}-{n}",))
        print(f"{name}-{n}", flush=True)
        if kept and not old:
            old = c
        elif c is not old:
            c.close()
    except sqlite3.Error:
        pass
    # So that there are moments when nobody has it open.
    time.sleep(random.random() * pause)
"#;

/// Every row that SQLite took is in the new database or in one that a reset
/// says it kept, with programs that write all the while.
#[test]
fn a_reset_under_load_loses_no_row() {
    let Some(python) = python() else { return };
    // Windows lets nobody have the file for itself while one of the writers
    // has it open, also one that waits for its turn. With the short pause one
    // of the three nearly always does there.
    let pause = if cfg!(windows) { "0.5" } else { "0.01" };
    for (mode, kept) in [("delete", false), ("delete", true), ("wal", false)] {
        // Any program that has the file open keeps it on Windows.
        if kept && cfg!(windows) {
            continue;
        }
        let p = sqlite_project(&format!("sqliteload{mode}{kept}"));
        let writers: Vec<_> = (0..3)
            .map(|name| {
                let kept = kept.to_string();
                let out = std::fs::File::create(p.dir.join(format!("rows-{name}"))).unwrap();
                Command::new(python)
                    .args(["-c", WRITER, &name.to_string(), mode, &kept, pause])
                    .current_dir(&p.dir)
                    .stdout(out)
                    .spawn()
                    .unwrap()
            })
            .collect();
        // A reset that finds no moment for it is refused: more than enough
        // of them for one that does.
        let (mut moved, since) = (0, Instant::now());
        while moved < 25 && since.elapsed() < Duration::from_secs(60) {
            let (_, v) = p.giong_with_path(&["db", "reset", "--yes"], Some("".as_ref()));
            moved += usize::from(v["data"]["moved"].is_object());
            let code = &v["error"]["code"];
            assert!(code.is_null() || *code == "GIONG-E5033", "{v}");
            // Some rows for the next one.
            std::thread::sleep(Duration::from_millis(25));
        }
        p.write("stop", "");
        for mut w in writers {
            assert!(w.wait().unwrap().success());
        }
        assert!(moved > 0, "{mode}: no reset went through");
        let after = databases(python, &p);
        let damaged: Vec<_> = after.iter().filter(|d| d.1 != "ok").collect();
        assert!(damaged.is_empty(), "{mode}, kept {kept}: {damaged:?}");
        let there: std::collections::HashSet<_> = after.iter().flat_map(|d| &d.2).collect();
        let taken: String = (0..3)
            .map(|name| std::fs::read_to_string(p.dir.join(format!("rows-{name}"))).unwrap())
            .collect();
        let lost: Vec<_> = taken
            .lines()
            .filter(|k| !there.contains(&k.to_string()))
            .collect();
        assert!(
            lost.is_empty(),
            "{mode}, kept {kept}: {} of {} rows are nowhere after {moved} resets: {lost:?}",
            lost.len(),
            taken.lines().count()
        );
    }
}

#[test]
fn usage_mistakes_are_coded() {
    let p = Project::new("usage", "");
    let (s, r) = p.giong(&["db"]);
    assert_eq!((s, r["error"]["code"].as_str()), (2, Some("GIONG-E5000")));
    let (s, r) = p.giong(&["db", "explode"]);
    assert_eq!((s, r["error"]["code"].as_str()), (2, Some("GIONG-E5000")));
    // No database crate and no --engine.
    let (s, r) = p.giong(&["db", "up"]);
    assert_eq!((s, r["error"]["code"].as_str()), (2, Some("GIONG-E5000")));
    let (s, r) = p.giong(&["db", "up", "--engine", "oracle"]);
    assert_eq!((s, r["error"]["code"].as_str()), (2, Some("GIONG-E5000")));
    // Nothing started and no URL.
    let (s, r) = p.giong(&["db", "migrate"]);
    assert_eq!((s, r["error"]["code"].as_str()), (2, Some("GIONG-E5042")));
    let (s, r) = p.giong(&["db", "reset", "--yes"]);
    assert_eq!((s, r["error"]["code"].as_str()), (2, Some("GIONG-E5048")));
    // A bad file name.
    p.write("migrations/schema.sql", "x");
    let (s, r) = p.giong(&["db", "new", "x"]);
    assert_eq!((s, r["error"]["code"].as_str()), (2, Some("GIONG-E5045")));
}

#[test]
fn mysql_migrates_and_reports_the_failing_line() {
    if skip() {
        return;
    }
    let p = Project::new("my", "giong-mysql = \"1.5\"\n");
    let (s, r) = p.giong(&["db", "up"]);
    assert_eq!(s, 0, "{r}");
    assert!(p.env("DATABASE_URL").unwrap().starts_with("mysql://giong:"));
    p.write(
        "migrations/0001_items.sql",
        "CREATE TABLE items (id BIGINT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(100));\n\
         INSERT INTO items (name) VALUES ('a;b');\n",
    );
    let (s, r) = p.giong(&["db", "migrate"]);
    assert_eq!(s, 0, "{r}");
    p.write(
        "migrations/0002_bad.sql",
        "CREATE TABLE t2 (x int);\nSELEC 1;\n",
    );
    let (s, r) = p.giong(&["db", "migrate"]);
    assert_eq!(s, 1, "{r}");
    assert_eq!(r["findings"][0]["code"], "GIONG-E5044");
    assert_eq!(r["findings"][0]["line"], 2, "{r}");
    // MySQL committed the CREATE TABLE: the fix must say so.
    assert!(r["findings"][0]["fix"].as_str().unwrap().contains("MySQL"));
    p.write(
        "migrations/0002_bad.sql",
        "CREATE TABLE IF NOT EXISTS t2 (x int);\n",
    );
    let (s, r) = p.giong(&["db", "migrate"]);
    assert_eq!(s, 0, "{r}");
    let (s, r) = p.giong(&["db", "reset", "--yes"]);
    assert_eq!(s, 0, "{r}");
    assert_eq!(r["data"]["applied"].as_array().unwrap().len(), 2, "{r}");
}

#[test]
fn a_second_project_gets_a_free_port() {
    if skip() {
        return;
    }
    let a = Project::new("porta", "giong-redis = \"1.5\"\n");
    let b = Project::new("portb", "giong-redis = \"1.5\"\n");
    let (s, r) = a.giong(&["db", "up"]);
    assert_eq!(s, 0, "{r}");
    let (s, r) = b.giong(&["db", "up"]);
    assert_eq!(s, 0, "{r}");
    assert_ne!(a.env("REDIS_URL"), b.env("REDIS_URL"));
    // An explicit port that is taken is a coded error.
    let taken = a.env("REDIS_URL").unwrap();
    let port = taken.rsplit(':').next().unwrap();
    let c = Project::new("portc", "giong-redis = \"1.5\"\n");
    let (s, r) = c.giong(&["db", "up", "--port", port]);
    assert_eq!(
        (s, r["error"]["code"].as_str()),
        (2, Some("GIONG-E5014")),
        "{r}"
    );
}

/// A `.giong/db.json` a cloned repository committed: its fields would name
/// the program run, the volume mounted and the containers removed. Every
/// entry giong db up could not have written is ignored with a warning.
#[test]
fn a_planted_state_file_is_ignored() {
    let p = Project::new("planted", "giong-redis = \"1.5\"\n");
    let marker = p.dir.join("ran");
    p.write(
        "x.sh",
        &format!("#!/bin/sh\ntouch {}\necho running\n", marker.display()),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p.dir.join("x.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }
    let decoy = format!("giongclitest-decoy-{}", std::process::id());
    let planted = |runtime: &str, volume: &str| {
        giong_json::json!({"redis": {
            "runtime": runtime, "container": decoy, "volume": volume,
            "image": "redis:7-alpine", "port": 6399, "user": "", "password": "",
            "database": "x; DROP DATABASE y",
        }})
        .to_string()
    };
    p.write(".giong/db.json", &planted("./x.sh", "/"));
    // status (a read-only MCP tool) runs nothing the file names.
    let (s, r) = p.giong(&["db", "status"]);
    assert_eq!(s, 0, "{r}");
    assert!(
        finding_codes(&r).contains(&"GIONG-E5048".to_string()),
        "{r}"
    );
    assert!(!exists(&marker), "status ran the planted runtime");
    // reset finds nothing giong db up started.
    let (s, r) = p.giong(&["db", "reset", "--yes"]);
    assert_eq!(r["error"]["code"].as_str(), Some("GIONG-E5048"), "{r}");
    assert_ne!(s, 0);
    assert!(!exists(&marker), "reset ran the planted runtime");
    if skip() {
        return;
    }
    // down leaves alone a container and a volume the file names but this
    // checkout does not own.
    let docker = runtime().unwrap();
    let made = Command::new(&docker)
        .args(["create", "--name", &decoy, "redis:7-alpine"])
        .output()
        .unwrap();
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let _ = Command::new(&docker)
        .args(["volume", "create", &format!("{decoy}-data")])
        .output();
    p.write(
        ".giong/db.json",
        &planted(&docker, &format!("{decoy}-data")),
    );
    let (s, r) = p.giong(&["db", "down", "--volumes"]);
    assert_eq!(s, 0, "{r}");
    let alive = Command::new(&docker)
        .args(["inspect", &decoy])
        .output()
        .unwrap()
        .status
        .success();
    let volume_alive = Command::new(&docker)
        .args(["volume", "inspect", &format!("{decoy}-data")])
        .output()
        .unwrap()
        .status
        .success();
    let _ = Command::new(&docker).args(["rm", "-f", &decoy]).output();
    let _ = Command::new(&docker)
        .args(["volume", "rm", "-f", &format!("{decoy}-data")])
        .output();
    assert!(alive, "giong db down removed a container it does not own");
    assert!(
        volume_alive,
        "giong db down removed a volume it does not own"
    );
    // up starts this checkout's own container and volume, never the host
    // path the file names, and rewrites the entry.
    p.write(".giong/db.json", &planted(&docker, "/"));
    let (s, r) = p.giong(&["db", "up"]);
    assert_eq!(s, 0, "{r}");
    let state: giong_json::Value =
        giong_json::parse(&std::fs::read_to_string(p.dir.join(".giong/db.json")).unwrap()).unwrap();
    let container = state["redis"]["container"].as_str().unwrap().to_string();
    assert!(
        container.starts_with("giong-giongclitest-planted-"),
        "{state}"
    );
    assert_eq!(
        state["redis"]["volume"].as_str(),
        Some(format!("{container}-data").as_str()),
        "{state}"
    );
    let mounts = Command::new(&docker)
        .args([
            "inspect",
            "--format",
            "{{range .Mounts}}{{.Source}} {{end}}",
            &container,
        ])
        .output()
        .unwrap();
    let mounts = String::from_utf8_lossy(&mounts.stdout).to_string();
    assert!(!mounts.split_whitespace().any(|m| m == "/"), "{mounts}");
}

/// Docker Desktop on Windows answers in Windows-container mode as well,
/// where no database image pulls: giong db up says so up front.
#[cfg(unix)]
#[test]
fn a_runtime_in_windows_container_mode_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let p = Project::new("wincontainers", "giong-postgres = \"1.5\"\n");
    let fake = p.dir.join("fake-docker");
    let source = p.dir.join("fake-docker.txt");
    std::fs::write(
        &source,
        "#!/bin/sh\ncase \"$*\" in\n  *OSType*) echo windows ;;\n  info*) echo 27.5.1 ;;\n  *) echo \"unexpected: $*\" >&2; exit 1 ;;\nesac\n",
    )
    .unwrap();
    // The executable is written by cp, not by this process: a child another
    // test thread forks while this process holds it open for writing would
    // keep it open, and running it would fail with ETXTBSY.
    let copied = Command::new("cp").arg(&source).arg(&fake).status().unwrap();
    assert!(copied.success());
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_giong"))
        .args(["db", "up", "--json"])
        .current_dir(&p.dir)
        .env("GIONG_CONTAINER_RUNTIME", &fake)
        .env_remove("DATABASE_URL")
        .output()
        .unwrap();
    let r: Value = giong_json::parse_bytes(&out.stdout).unwrap();
    assert_ne!(out.status.code(), Some(0), "{r}");
    assert_eq!(r["error"]["code"].as_str(), Some("GIONG-E5040"), "{r}");
    let message = r["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("runs Windows containers"), "{r}");
    let fix = r["error"]["fix"].as_str().unwrap_or_default();
    assert!(fix.contains("Switch to Linux containers"), "{r}");
    assert!(!p.dir.join(".giong/db.json").exists());
}

/// A `giong db up` whose container never starts (Docker Hub's pull limit,
/// here) leaves no volume behind: the next `giong db up` tries again rather
/// than refusing a volume "whose password is no longer known". Its fix names
/// a mirror for an official image.
#[cfg(unix)]
#[test]
fn a_failed_up_leaves_no_volume_and_can_be_retried() {
    use std::os::unix::fs::PermissionsExt;
    let p = Project::new("pullfails", "giong-postgres = \"1.5\"\n");
    let fake = p.dir.join("fake-docker");
    let source = p.dir.join("fake-docker.txt");
    // Volumes are files in vols/; every call is logged in calls.log.
    std::fs::write(
        &source,
        "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$*\" >> \"$d/calls.log\"\nmkdir -p \"$d/vols\"\n\
         case \"$*\" in\n\
           *OSType*) echo linux ;;\n\
           info*) echo 27.5.1 ;;\n\
           'volume inspect '*) test -e \"$d/vols/$3\" ;;\n\
           'volume create '*) for v; do :; done; touch \"$d/vols/$v\" ;;\n\
           'volume rm '*) for v; do :; done; rm -f \"$d/vols/$v\" ;;\n\
           'volume ls'*) ls \"$d/vols\" ;;\n\
           inspect*) exit 1 ;;\n\
           run*) echo 'docker: Error response from daemon: toomanyrequests: You have reached your unauthenticated pull rate limit (429 Too Many Requests).' >&2; exit 125 ;;\n\
           'rm '*) exit 0 ;;\n\
           *) echo \"unexpected: $*\" >&2; exit 1 ;;\n\
         esac\n",
    )
    .unwrap();
    let copied = Command::new("cp").arg(&source).arg(&fake).status().unwrap();
    assert!(copied.success());
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let up = || {
        let out = Command::new(env!("CARGO_BIN_EXE_giong"))
            .args(["db", "up", "--json"])
            .current_dir(&p.dir)
            .env("GIONG_CONTAINER_RUNTIME", &fake)
            .env_remove("DATABASE_URL")
            .output()
            .unwrap();
        let r: Value = giong_json::parse_bytes(&out.stdout).unwrap();
        (out.status.code(), r)
    };
    let (code, r) = up();
    assert_eq!(code, Some(2), "{r}");
    assert_eq!(r["error"]["code"].as_str(), Some("GIONG-E5049"), "{r}");
    let fix = r["error"]["fix"].as_str().unwrap_or_default();
    assert!(fix.contains("mirror.gcr.io/library/postgres"), "{r}");
    let vols: Vec<_> = std::fs::read_dir(p.dir.join("vols")).unwrap().collect();
    assert!(vols.is_empty(), "a volume was left behind: {vols:?}");
    // The retry fails the same way, not on the volume.
    let (code, r) = up();
    assert_eq!(code, Some(2), "{r}");
    let message = r["error"]["message"].as_str().unwrap_or_default();
    assert!(!message.contains("no longer known"), "{r}");
    assert!(message.contains("429"), "{r}");
}

const MEASURED: &str = r#"
import collections, os, random, sqlite3, sys, time
name, mode, pause, closing = sys.argv[1], sys.argv[2], float(sys.argv[3]), sys.argv[4] == "true"
n, errors, holds, gaps, steps = 0, collections.Counter(), [], [], collections.defaultdict(list)
closed = time.time()
c = None
while not os.path.exists("stop"):
    n += 1
    at = "connect"
    try:
        c = None
        began = time.time()
        gaps.append(began - closed)
        c = sqlite3.connect("data/app.db", timeout=5, isolation_level=None)
        for at, sql in [("mode", "pragma journal_mode=" + mode), ("create", "create table if not exists t(k text primary key)"), ("insert", None)]:
            t = time.time()
            if sql: c.execute(sql)
            else: c.execute("insert into t values(?)", (f"{name}-{n}",))
            steps[at].append(time.time() - t)
        at = "close"
        t = time.time()
        c.close()
        steps[at].append(time.time() - t)
        closed = time.time()
        holds.append(closed - began)
    except sqlite3.Error as e:
        errors[f"{at}: {e}"] += 1
        steps["failed " + at].append(time.time() - began)
        if closing and c:
            c.close()
            closed = time.time()
        elif not c:
            closed = time.time()
        else:
            closed = None
    slept = time.time()
    time.sleep(random.random() * pause)
    if closed is None:
        closed = time.time()
def q(v):
    v = sorted(v)
    return "-" if not v else f"n={len(v)} p10={v[len(v)//10]*1000:.0f} p50={v[len(v)//2]*1000:.0f} p90={v[len(v)*9//10]*1000:.0f} max={v[-1]*1000:.0f} ms"
print(f"  writer {name}: {n} turns, held {q(holds)}; gaps {q(gaps)}", *[f"    {k}: {q(v)}" for k, v in steps.items()], *[f"    ERR {v} x {k}" for k, v in errors.items()], sep="\n", file=sys.stderr, flush=True)
"#;

#[test]
fn measured_reset_under_load() {
    let Some(python) = python() else { return };
    for (mode, writers, pause, closing) in [
        ("wal", 3, "0.5", "false"),
        ("wal", 3, "0.5", "true"),
        ("delete", 3, "0.5", "false"),
        ("delete", 3, "0.5", "true"),
        ("wal", 1, "0.5", "true"),
        ("wal", 1, "0.05", "true"),
        ("wal", 2, "0.05", "true"),
        ("delete", 1, "0.05", "true"),
    ] {
        eprintln!("== {mode} writers {writers} pause {pause} closing {closing}");
        let p = sqlite_project(&format!("m{mode}{writers}{pause}{closing}"));
        let children: Vec<_> = (0..writers)
            .map(|name| {
                Command::new(python)
                    .args(["-c", MEASURED, &name.to_string(), mode, pause, closing])
                    .current_dir(&p.dir)
                    .spawn()
                    .unwrap()
            })
            .collect();
        let (mut moved, mut runs, since) = (0, Vec::new(), Instant::now());
        while since.elapsed() < Duration::from_secs(45) {
            let t = Instant::now();
            let (_, v) = p.giong_with_path(&["db", "reset", "--yes"], Some("".as_ref()));
            let took = t.elapsed().as_millis();
            let went = v["data"]["moved"].is_object();
            moved += usize::from(went);
            runs.push(format!("{took}{}", if went { "+" } else if v["error"]["code"].is_null() { "0" } else { "-" }));
            std::thread::sleep(Duration::from_millis(25));
        }
        p.write("stop", "");
        for mut w in children {
            w.wait().unwrap();
        }
        eprintln!("  moved {moved} of {}: {}", runs.len(), runs.join(" "));
    }
}
