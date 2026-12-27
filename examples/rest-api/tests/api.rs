//! The API end to end: a throwaway PostgreSQL cluster and Redis server, the
//! app served over HTTPS on a free port, and giong-http's client.
//!
//! PostgreSQL is found through `GIONG_PG_BIN`, then in
//! `/usr/lib/postgresql/<version>/bin`, then on `PATH`; Redis through
//! `GIONG_REDIS_BIN` (the directory that holds `redis-server`), then on
//! `PATH`. Without them the test is skipped,
//! unless `GIONG_PG_REQUIRED=1` or `GIONG_REDIS_REQUIRED=1` (CI sets both).

#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong_http::client::Client;
use giong_tls::{Certificates, TlsAcceptor, TlsConnector};
use giong_web::Server;
use rest_api::{app, AccessLog, State};

/// A child process that ends with the test, even if the test binary dies.
struct Daemon {
    child: Child,
    #[cfg(unix)]
    stop: i32,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: no memory is involved; the child was not waited for yet.
        unsafe {
            libc::kill(self.child.id() as i32, self.stop);
        }
        #[cfg(windows)]
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How PostgreSQL is stopped: an immediate shutdown. Killed, a server leaves
/// its shared memory behind until the machine starts again, and macOS has
/// room for that of 32.
#[cfg(unix)]
const PG_STOP: i32 = libc::SIGQUIT;
#[cfg(unix)]
const REDIS_STOP: i32 = libc::SIGKILL;
/// Windows has no signals: `Daemon` kills both.
#[cfg(windows)]
const PG_STOP: i32 = 0;
#[cfg(windows)]
const REDIS_STOP: i32 = 0;

fn spawn(cmd: &mut Command, uid: Option<(u32, u32)>, stop: i32) -> Daemon {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    as_owner(cmd, uid);
    // Linux only: elsewhere a killed test binary leaves the server running.
    #[cfg(target_os = "linux")]
    // SAFETY: prctl is async-signal-safe and touches only the child.
    unsafe {
        cmd.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, stop);
            Ok(())
        });
    }
    #[cfg(windows)]
    let _ = stop;
    Daemon {
        child: cmd.spawn().expect("start the server"),
        #[cfg(unix)]
        stop,
    }
}

/// Runs `cmd` as `owner` (see [`pg_user`]).
#[cfg(unix)]
fn as_owner(cmd: &mut Command, owner: Option<(u32, u32)>) {
    if let Some((u, g)) = owner {
        cmd.uid(u).gid(g);
    }
}

/// Windows: the servers run as the test's user.
#[cfg(windows)]
fn as_owner(_: &mut Command, _: Option<(u32, u32)>) {}

/// `name` with the system's suffix for programs (`.exe` on Windows).
fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn required(var: &str) -> bool {
    std::env::var_os(var).is_some_and(|v| v == "1")
}

fn pg_bin() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("GIONG_PG_BIN") {
        return Some(dir.into());
    }
    let mut versions: Vec<PathBuf> = std::fs::read_dir("/usr/lib/postgresql")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path().join("bin"))
        .filter(|bin| bin.join(exe("initdb")).exists())
        .collect();
    versions.sort();
    // The GitHub runners' Windows images name theirs in PGBIN.
    let pgbin = std::env::var_os("PGBIN")
        .map(PathBuf::from)
        .filter(|bin| bin.join(exe("initdb")).exists());
    versions.pop().or(pgbin).or_else(|| on_path("initdb"))
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).find(|dir| dir.join(exe(name)).exists())
}

/// PostgreSQL refuses to run as root: then it runs as `postgres`.
#[cfg(unix)]
fn pg_user() -> Option<(u32, u32)> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return None;
    }
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let f: Vec<&str> = line.split(':').collect();
        (f[0] == "postgres").then(|| (f[2].parse().unwrap(), f[3].parse().unwrap()))
    })
}

/// Windows: the server runs as the test's user.
#[cfg(windows)]
fn pg_user() -> Option<(u32, u32)> {
    None
}

#[cfg(unix)]
fn chown(path: &Path, owner: Option<(u32, u32)>) {
    if let Some((u, g)) = owner {
        std::os::unix::fs::chown(path, Some(u), Some(g)).unwrap();
    }
}

#[cfg(windows)]
fn chown(_: &Path, _: Option<(u32, u32)>) {}

fn wait_for(path: &Path, what: &str) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{what} did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A cluster listening on a Unix socket only; its URL.
fn postgres(dir: &Path, bin: &Path) -> (Daemon, String) {
    let owner = pg_user();
    let (data, socket) = (dir.join("pg"), dir.join("pg-socket"));
    std::fs::create_dir_all(&socket).unwrap();
    chown(dir, owner);
    chown(&socket, owner);
    let mut initdb = Command::new(bin.join(exe("initdb")));
    initdb
        .arg("-D")
        .arg(&data)
        .args(["-U", "postgres", "-A", "trust", "--no-sync"]);
    as_owner(&mut initdb, owner);
    let out = initdb.output().expect("run initdb");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let daemon = spawn(
        Command::new(bin.join(exe("postgres")))
            .arg("-D")
            .arg(&data)
            .args(["-c", "listen_addresses=", "-c", "fsync=off", "-c"])
            .arg(format!("unix_socket_directories={}", socket.display())),
        owner,
        PG_STOP,
    );
    wait_for(&socket.join(".s.PGSQL.5432"), "PostgreSQL");
    // The socket appears a moment before connections are accepted.
    std::thread::sleep(Duration::from_millis(300));
    let url = format!(
        "postgres://postgres@/postgres?host={}&connect_timeout=10",
        socket.display()
    );
    (daemon, url)
}

/// The segment of System V shared memory that the cluster in `dir` runs with,
/// by its line in postmaster.pid; `None` where the system has none.
#[cfg(target_os = "linux")]
fn shared_memory(dir: &Path) -> Option<String> {
    let pid = std::fs::read_to_string(dir.join("pg/postmaster.pid")).unwrap();
    let id = pid.lines().nth(6)?.split_whitespace().nth(1)?;
    Some(id.to_owned())
}

/// Whether the system still has the segment `id` of shared memory.
#[cfg(target_os = "linux")]
fn has_shared_memory(id: &str) -> bool {
    std::fs::read_to_string("/proc/sysvipc/shm")
        .unwrap_or_default()
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(id))
}

/// A Redis server on a Unix socket; its URL.
#[cfg(unix)]
fn redis(dir: &Path, bin: &Path) -> (Daemon, String) {
    let socket = dir.join("redis.sock");
    let daemon = spawn(
        Command::new(bin)
            .args(["--port", "0", "--save", "", "--appendonly", "no"])
            .arg("--unixsocket")
            .arg(&socket),
        None,
        REDIS_STOP,
    );
    wait_for(&socket, "Redis");
    (daemon, format!("redis+unix://{}", socket.display()))
}

/// A Redis server on a loopback port; its URL. Redis for Windows (its
/// Cygwin and MSYS2 builds) emulates Unix sockets with a file that
/// Winsock's own Unix sockets cannot reach.
#[cfg(windows)]
fn redis(dir: &Path, bin: &Path) -> (Daemon, String) {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let daemon = spawn(
        Command::new(bin)
            .args(["--port", &port.to_string(), "--bind", "127.0.0.1"])
            .args(["--save", "", "--appendonly", "no", "--dir"])
            .arg(dir),
        None,
        REDIS_STOP,
    );
    let start = Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "Redis did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    (daemon, format!("redis://127.0.0.1:{port}"))
}

/// A certificate for `localhost`, and a client that trusts it.
fn tls() -> (TlsAcceptor, Client) {
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let acceptor = TlsAcceptor::with_certificates(
        &Certificates::from_pem(cert.pem().as_bytes(), key.serialize_pem().as_bytes()).unwrap(),
    )
    .unwrap();
    let connector = TlsConnector::with_root_pem(cert.pem().as_bytes()).unwrap();
    (acceptor, Client::builder().tls(connector).build())
}

fn state(db_url: &str, cache_url: &str) -> State {
    State {
        db: giong_postgres::Pool::new(giong_postgres::Config::from_url(db_url).unwrap(), 2),
        cache: giong_redis::Pool::new(giong_redis::Config::from_url(cache_url).unwrap(), 1),
        cache_ttl: Duration::from_secs(60),
    }
}

/// Serves an app over HTTPS on a free port of this worker; its base URL.
fn serve(state: State, acceptor: TlsAcceptor) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = app(state, AccessLog::Off);
    giong::spawn(async move { Server::new().serve_tls(listener, acceptor, app).await });
    format!("https://localhost:{port}")
}

#[test]
fn crud_through_the_cache_over_https() {
    // GIONG_REDIS_BIN is the directory that holds redis-server.
    let redis_dir = std::env::var_os("GIONG_REDIS_BIN").map(PathBuf::from);
    let redis_bin = redis_dir
        .or_else(|| on_path("redis-server"))
        .map(|dir| dir.join(exe("redis-server")));
    let pg = pg_bin();
    // Each variable makes its own server a must: CI's Windows runners have
    // PostgreSQL (and set GIONG_PG_REQUIRED) but no Redis.
    assert!(
        pg.is_some() || !required("GIONG_PG_REQUIRED"),
        "PostgreSQL is required but was not found"
    );
    assert!(
        redis_bin.is_some() || !required("GIONG_REDIS_REQUIRED"),
        "Redis is required but was not found"
    );
    let (Some(pg), Some(redis_bin)) = (pg, redis_bin) else {
        eprintln!("skipping: PostgreSQL or Redis not found");
        return;
    };
    let dir = std::env::temp_dir().join(format!("rest-api-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (pg, db_url) = postgres(&dir, &pg);
    let (redis, cache_url) = redis(&dir, &redis_bin);

    giong::block_on(async {
        let (acceptor, client) = tls();
        // The tables, as the service makes them at start.
        let config = giong_postgres::Config::from_url(&db_url).unwrap();
        let applied = rest_api::migrations::apply(&config).await.unwrap();
        assert_eq!(applied, ["0001_init.sql"]);
        let setup = state(&db_url, &cache_url);
        let base = serve(setup, acceptor.clone());
        let url = |path: &str| format!("{base}{path}");

        let resp = client.get(&url("/ready")).send().await.unwrap();
        assert_eq!((resp.status(), resp.text().unwrap()), (200, "ready"));

        // Create.
        let resp = client
            .post(&url("/users"))
            .header("Content-Type", "application/json")
            .body(r#"{"name":"  Ada Lovelace ","email":"ada@example.com"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201, "{}", resp.text().unwrap());
        let created: serde_json::Value = serde_json::from_slice(resp.body()).unwrap();
        let id = created["id"].as_i64().unwrap();
        assert_eq!(
            resp.header("location"),
            Some(format!("/users/{id}").as_str())
        );
        assert_eq!(created["name"], "Ada Lovelace");
        assert!(created["created_at"].as_str().unwrap().ends_with('Z'));

        let resp = client
            .post(&url("/users"))
            .header("Content-Type", "application/json")
            .body(r#"{"name":"Ada again","email":"ada@example.com"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409);
        assert!(resp.text().unwrap().contains("\"code\":\"email_taken\""));

        let resp = client
            .post(&url("/users"))
            .header("Content-Type", "application/json")
            .body(r#"{"name":"","email":"nobody"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 422);
        assert!(resp.text().unwrap().contains("\"code\":\"invalid_name\""));

        // Read: from PostgreSQL first, from Redis next.
        let first = client
            .get(&url(&format!("/users/{id}")))
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), 200);
        assert_eq!(first.header("x-cache"), Some("miss"));
        let second = client
            .get(&url(&format!("/users/{id}")))
            .send()
            .await
            .unwrap();
        assert_eq!(second.header("x-cache"), Some("hit"));
        assert_eq!(first.body(), second.body());
        let resp = client.get(&url("/users/999999")).send().await.unwrap();
        assert_eq!(resp.status(), 404);
        let resp = client.get(&url("/users/abc")).send().await.unwrap();
        assert_eq!(resp.status(), 400);

        // Update: the cached copy goes.
        let resp = client
            .put(&url(&format!("/users/{id}")))
            .header("Content-Type", "application/json")
            .body(r#"{"name":"Ada King","email":"ada@example.com"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{}", resp.text().unwrap());
        let resp = client
            .get(&url(&format!("/users/{id}")))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.header("x-cache"), Some("miss"));
        assert!(resp.text().unwrap().contains("\"name\":\"Ada King\""));

        // Pages, and the export.
        for n in 0..4 {
            let body = format!(r#"{{"name":"User {n}","email":"user{n}@example.com"}}"#);
            let resp = client
                .post(&url("/users"))
                .header("Content-Type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 201);
        }
        let resp = client.get(&url("/users?limit=2")).send().await.unwrap();
        let page: serde_json::Value = serde_json::from_slice(resp.body()).unwrap();
        assert_eq!(page["users"].as_array().unwrap().len(), 2);
        let after = page["next_after"].as_i64().unwrap();
        let resp = client
            .get(&url(&format!("/users?limit=10&after={after}")))
            .send()
            .await
            .unwrap();
        let page: serde_json::Value = serde_json::from_slice(resp.body()).unwrap();
        assert_eq!(page["users"].as_array().unwrap().len(), 3);
        assert!(page["next_after"].is_null());
        let resp = client.get(&url("/users?limit=0")).send().await.unwrap();
        assert_eq!(resp.status(), 400);

        let resp = client.get(&url("/users/export")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        // Streamed: the client and the server agree on HTTP/2 through ALPN,
        // where a body sent as it is made has no length.
        assert_eq!(resp.version(), giong_http::Version::Http2);
        assert_eq!(resp.header("content-length"), None);
        let text = resp.text().unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0]["name"], "Ada King");

        // Delete.
        let resp = client
            .delete(&url(&format!("/users/{id}")))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);
        let resp = client
            .get(&url(&format!("/users/{id}")))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
        let resp = client
            .delete(&url(&format!("/users/{id}")))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);

        // With the cache unreachable: reads still work, /ready says no.
        let (acceptor, client) = tls();
        let missing = format!("redis+unix://{}", dir.join("nothing.sock").display());
        let base = serve(state(&db_url, &missing), acceptor);
        let resp = client
            .get(&format!("{base}/users/{after}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.header("x-cache"), Some("miss"));
        let resp = client.get(&format!("{base}/ready")).send().await.unwrap();
        assert_eq!(resp.status(), 503);
    });
    #[cfg(target_os = "linux")]
    let shared = shared_memory(&dir).filter(|id| has_shared_memory(id));
    drop((pg, redis));
    #[cfg(target_os = "linux")]
    if let Some(id) = shared {
        assert!(!has_shared_memory(&id), "PostgreSQL left its shared memory");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
