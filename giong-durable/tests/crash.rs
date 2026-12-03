//! Crash injection: a child process runs workflows and is killed with
//! SIGKILL at random moments, again and again, until one run finishes them
//! all. Then the effects are checked:
//! - a transactional step's write happened exactly once (PostgreSQL);
//! - a plain step's effect, keyed with `Run::key()`, happened exactly once
//!   however often the step ran (at least once);
//! - every workflow finished with the output its steps imply.
//!
//! The child is this test binary run again with `GIONG_DURABLE_CRASH_CHILD`
//! set. `GIONG_DURABLE_CRASH_KILLS` sets how many kills to aim for (default
//! 40), `GIONG_DURABLE_CRASH_WORKFLOWS` how many workflows (default 200). The
//! PostgreSQL case needs a server; see `common/pg.rs` for how one is found
//! or started.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use giong_durable::{Code, Durable, Error, Journal, Run};

/// Workflows to run (`GIONG_DURABLE_CRASH_WORKFLOWS`, default 200): more
/// workflows leave room for more kills before they all finish.
fn workflows() -> u64 {
    std::env::var("GIONG_DURABLE_CRASH_WORKFLOWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200)
}
const STEPS: u32 = 5;
const CONCURRENCY: usize = 16;

/// A child is killed `KILL_FROM_US` to `KILL_FROM_US + KILL_SPAN_US`
/// microseconds after it starts.
const KILL_FROM_US: u64 = 3_000;
const KILL_SPAN_US: u64 = 40_000;

fn kills() -> usize {
    std::env::var("GIONG_DURABLE_CRASH_KILLS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40)
}

/// A small xorshift, seeded from the clock: the kill moments.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Runs the child until one run exits by itself, killing it at random
/// moments before that. Returns how many times it was killed.
fn run_with_kills(case: &str, env: &[(&str, String)]) -> usize {
    let exe = std::env::current_exe().unwrap();
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
        | 1;
    eprintln!("crash seed {seed}");
    let mut rng = Rng(seed);
    let mut killed = 0;
    let target = kills();
    for round in 0.. {
        assert!(round < target * 20, "the workflows never finished");
        let mut cmd = Command::new(&exe);
        cmd.args([case, "--exact", "--nocapture", "--test-threads=1"])
            .env("GIONG_DURABLE_CRASH_CHILD", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        if killed < target {
            // Most kills land while workflows run: a fresh run's workflows
            // take at least twice the latest kill moment (see `talk`).
            let wait = Duration::from_micros(KILL_FROM_US + rng.next() % KILL_SPAN_US);
            let deadline = Instant::now() + wait;
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(status.success(), "the child failed: {status}");
                    return killed;
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            // SAFETY: a plain system call on a child process we started.
            unsafe { libc_kill(child.id() as i32) };
            let _ = child.wait();
            killed += 1;
        } else {
            let status = child.wait().unwrap();
            assert!(status.success(), "the child failed: {status}");
            return killed;
        }
    }
    unreachable!()
}

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

unsafe fn libc_kill(pid: i32) {
    kill(pid, 9);
}

fn child() -> bool {
    std::env::var_os("GIONG_DURABLE_CRASH_CHILD").is_some()
}

/// Recovers the unfinished workflows, then starts the ones never started,
/// `CONCURRENCY` at a time, each through `body`. A start refused as a
/// duplicate is a workflow an earlier run started: finished, or recovered
/// here.
async fn drive<J, F, Fut>(d: &Durable<J>, body: F)
where
    J: Journal,
    F: Fn(Run<J>) -> Fut + Clone + 'static,
    Fut: std::future::Future<Output = Result<u64, Error>> + 'static,
{
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    let recovered = Rc::new(RefCell::new(d.recover().await.unwrap()));
    let next = Rc::new(Cell::new(0u64));
    let n = workflows();
    let mut tasks = Vec::new();
    for _ in 0..CONCURRENCY {
        let (recovered, next, body, d) = (recovered.clone(), next.clone(), body.clone(), d.clone());
        tasks.push(giong::spawn(async move {
            loop {
                let popped = recovered.borrow_mut().pop();
                let run = match popped {
                    Some(run) => run,
                    None => {
                        let id = next.get();
                        if id == n {
                            break;
                        }
                        next.set(id + 1);
                        match d.start(id, &id).await {
                            Ok(run) => run,
                            Err(e) if e.code() == Code::DurableAlreadyStarted => continue,
                            Err(e) => panic!("{e}"),
                        }
                    }
                };
                body(run).await.unwrap();
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
}

/// A message to itself, a nap and the message back, before the steps: the
/// message is sent once (keyed with its step) and received once (recorded,
/// then marked), however the kills fall.
///
/// Each execution also pauses (not durably) for long enough that a run
/// doing every workflow lasts at least twice the latest kill moment: on a
/// fast machine the work alone can finish before it, and the first kill
/// would never land (#625).
async fn talk<J: Journal>(run: &mut Run<J>) -> Result<(), Error> {
    let per_task = workflows().div_ceil(CONCURRENCY as u64).max(1);
    let pause = 2 * (KILL_FROM_US + KILL_SPAN_US) / per_task;
    giong::time::sleep(Duration::from_micros(pause)).await;
    let id = run.id();
    run.send(id, "self", &id).await?;
    run.sleep("nap", Duration::from_millis(1)).await?;
    let got: Option<u64> = run.recv("self", Duration::from_secs(60)).await?;
    assert_eq!(got, Some(id), "workflow {id} got its message");
    let again: Option<u64> = run.recv("self", Duration::ZERO).await?;
    assert_eq!(again, None, "workflow {id} got its message twice");
    Ok(())
}

fn expected(id: u64) -> u64 {
    id * 10 + STEPS as u64
}

mod file {
    use super::*;
    use giong_durable::file::FileJournal;
    use std::io::Write;

    /// Records an attempt of the step keyed `key`: one line appended in one
    /// write, which a kill of this process cannot tear or lose.
    fn attempt(dir: &Path, key: &str) {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("attempts"))
            .unwrap();
        f.write_all(format!("{key}\n").as_bytes()).unwrap();
    }

    #[test]
    fn file_crash_child() {
        if !child() {
            return;
        }
        let dir = std::path::PathBuf::from(std::env::var("GIONG_DURABLE_CRASH_DIR").unwrap());
        giong::block_on(async {
            let d = Durable::new(FileJournal::open(dir.join("journal.log")).unwrap());
            drive(&d, move |mut run| {
                let dir = dir.clone();
                async move {
                    talk(&mut run).await?;
                    let mut v: u64 = run.input::<u64>()? * 10;
                    for s in 0..STEPS {
                        let key = run.key();
                        let dir = dir.clone();
                        v = run
                            .step(&format!("s{s}"), move || async move {
                                attempt(&dir, &key);
                                v + 1
                            })
                            .await?;
                    }
                    run.finish(v).await
                }
            })
            .await;
        });
    }

    #[test]
    fn file_journal_survives_random_kills() {
        if child() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let killed = run_with_kills(
            "file::file_crash_child",
            &[("GIONG_DURABLE_CRASH_DIR", dir.path().display().to_string())],
        );
        let lines = std::fs::read_to_string(dir.path().join("attempts")).unwrap();
        let attempts = lines.lines().count();
        let effects: std::collections::HashSet<&str> = lines.lines().collect();
        assert_eq!(
            effects.len() as u64,
            workflows() * STEPS as u64,
            "every step ran"
        );
        giong::block_on(async {
            let j = FileJournal::open(dir.path().join("journal.log")).unwrap();
            let cut = j.cut_on_open();
            let d = Durable::new(j);
            assert!(d.recover().await.unwrap().is_empty());
            for id in 0..workflows() {
                assert_eq!(d.output::<u64>(id).await.unwrap(), Some(expected(id)));
            }
            eprintln!(
                "file: {killed} kills, {} steps ran again after a kill, {cut} bytes cut on the last open",
                attempts - effects.len()
            );
        });
        assert!(killed > 0, "no kill landed: the test proved nothing");
    }
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::*;
    use giong_durable::sqlite::SqliteJournal;

    fn effects(dir: &Path) -> rusqlite::Connection {
        let c = rusqlite::Connection::open(dir.join("effects.db")).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;
             CREATE TABLE IF NOT EXISTS effects (key TEXT PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS attempts (key TEXT NOT NULL);",
        )
        .unwrap();
        c
    }

    #[test]
    fn sqlite_crash_child() {
        if !child() {
            return;
        }
        let dir = std::path::PathBuf::from(std::env::var("GIONG_DURABLE_CRASH_DIR").unwrap());
        let fx = std::rc::Rc::new(effects(&dir));
        giong::block_on(async {
            let d = Durable::new(SqliteJournal::open(dir.join("journal.db")).unwrap());
            drive(&d, move |mut run| {
                let fx = fx.clone();
                async move {
                    talk(&mut run).await?;
                    let mut v: u64 = run.input::<u64>()? * 10;
                    for s in 0..STEPS {
                        let key = run.key();
                        let fx = fx.clone();
                        v = run
                            .step(&format!("s{s}"), move || async move {
                                // The effect, made idempotent by its key.
                                fx.execute("INSERT INTO attempts VALUES (?1)", [&key])
                                    .unwrap();
                                fx.execute("INSERT OR IGNORE INTO effects VALUES (?1)", [&key])
                                    .unwrap();
                                v + 1
                            })
                            .await?;
                    }
                    run.finish(v).await
                }
            })
            .await;
        });
    }

    #[test]
    fn sqlite_journal_survives_random_kills() {
        if child() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let killed = run_with_kills(
            "sqlite::sqlite_crash_child",
            &[("GIONG_DURABLE_CRASH_DIR", dir.path().display().to_string())],
        );
        let fx = effects(dir.path());
        let n: i64 = fx
            .query_row("SELECT count(*) FROM effects", [], |r| r.get(0))
            .unwrap();
        let attempts: i64 = fx
            .query_row("SELECT count(*) FROM attempts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            n,
            (workflows() * STEPS as u64) as i64,
            "one effect per step"
        );
        assert!(attempts >= n);
        giong::block_on(async {
            let d = Durable::new(SqliteJournal::open(dir.path().join("journal.db")).unwrap());
            assert!(d.recover().await.unwrap().is_empty());
            for id in 0..workflows() {
                assert_eq!(d.output::<u64>(id).await.unwrap(), Some(expected(id)));
            }
        });
        let journal = rusqlite::Connection::open(dir.path().join("journal.db")).unwrap();
        let (sent, unmarked): (i64, i64) = journal
            .query_row(
                "SELECT count(*), coalesce(sum(1 - consumed), 0) FROM messages",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(sent, workflows() as i64, "one message per workflow");
        eprintln!(
            "sqlite: {killed} kills, {} steps ran again after a kill, \
             {unmarked} messages received but left unmarked by a kill",
            attempts - n
        );
        assert!(killed > 0, "no kill landed: the test proved nothing");
    }
}

#[cfg(feature = "postgres")]
mod postgres {
    use super::*;
    use giong_durable::postgres::PgJournal;
    use giong_postgres::{Config, Pool};

    #[test]
    fn pg_crash_child() {
        if !child() {
            return;
        }
        let url = std::env::var("GIONG_DURABLE_CRASH_URL").unwrap();
        giong::block_on(async {
            let pool = Pool::new(Config::from_url(&url).unwrap(), CONCURRENCY + 2);
            let d = Durable::new(PgJournal::new(pool.clone()));
            drive(&d, move |mut run| {
                let pool = pool.clone();
                async move {
                    talk(&mut run).await?;
                    let id = run.id() as i64;
                    let mut v: u64 = run.input::<u64>()? * 10;
                    for s in 0..STEPS as i32 {
                        if s % 2 == 0 {
                            // Exactly once: the write commits with the record.
                            v = run
                                .tx_step(&format!("s{s}"), move |tx| {
                                    Box::pin(async move {
                                        tx.execute(
                                            "UPDATE counters SET n = n + 1 WHERE workflow = $1 AND step = $2",
                                            &[&id, &s],
                                        )
                                        .await?;
                                        Ok(v + 1)
                                    })
                                })
                                .await?;
                        } else {
                            // At least once, idempotent by key.
                            let key = run.key();
                            let pool = pool.clone();
                            v = run
                                .step(&format!("s{s}"), move || async move {
                                    pool.execute("INSERT INTO attempts VALUES ($1)", &[&key])
                                        .await
                                        .unwrap();
                                    pool.execute(
                                        "INSERT INTO effects VALUES ($1) ON CONFLICT DO NOTHING",
                                        &[&key],
                                    )
                                    .await
                                    .unwrap();
                                    v + 1
                                })
                                .await?;
                        }
                    }
                    run.finish(v).await
                }
            })
            .await;
        });
    }

    #[test]
    fn pg_journal_survives_random_kills() {
        if child() {
            return;
        }
        let Some(base) = common::pg::url("postgres") else {
            return;
        };
        let url = common::pg::url("durable_crash").unwrap();
        giong::block_on(async {
            let admin = Pool::new(Config::from_url(&base).unwrap(), 2);
            let _ = admin
                .batch_execute("DROP DATABASE IF EXISTS durable_crash WITH (FORCE)")
                .await;
            admin
                .batch_execute("CREATE DATABASE durable_crash")
                .await
                .unwrap();
            let p = Pool::new(Config::from_url(&url).unwrap(), 2);
            PgJournal::migrate(&p).await.unwrap();
            p.batch_execute(&format!(
                "CREATE TABLE counters (workflow BIGINT, step INT, n INT NOT NULL, PRIMARY KEY (workflow, step));
                 INSERT INTO counters SELECT w, s, 0 FROM generate_series(0, {}) w, generate_series(0, {}) s;
                 CREATE TABLE effects (key TEXT PRIMARY KEY);
                 CREATE TABLE attempts (key TEXT NOT NULL);",
                workflows() - 1,
                STEPS - 1
            ))
            .await
            .unwrap();
        });
        let killed = run_with_kills(
            "postgres::pg_crash_child",
            &[("GIONG_DURABLE_CRASH_URL", url.clone())],
        );
        giong::block_on(async {
            let p = Pool::new(Config::from_url(&url).unwrap(), 2);
            let bad = p
                .query_one(
                    "SELECT count(*) FROM counters WHERE step % 2 = 0 AND n <> 1",
                    &[],
                )
                .await
                .unwrap();
            assert_eq!(
                bad.get::<i64>(0).unwrap(),
                0,
                "a transactional step ran twice or never"
            );
            let untouched = p
                .query_one(
                    "SELECT count(*) FROM counters WHERE step % 2 = 1 AND n <> 0",
                    &[],
                )
                .await
                .unwrap();
            assert_eq!(untouched.get::<i64>(0).unwrap(), 0);
            let n = p
                .query_one("SELECT count(*) FROM effects", &[])
                .await
                .unwrap();
            let n = n.get::<i64>(0).unwrap();
            let plain_steps = (STEPS / 2) as i64;
            assert_eq!(
                n,
                workflows() as i64 * plain_steps,
                "one effect per plain step"
            );
            let attempts = p
                .query_one("SELECT count(*) FROM attempts", &[])
                .await
                .unwrap();
            let attempts = attempts.get::<i64>(0).unwrap();
            let d = Durable::new(PgJournal::new(p.clone()));
            assert!(d.recover().await.unwrap().is_empty());
            for id in 0..workflows() {
                assert_eq!(d.output::<u64>(id).await.unwrap(), Some(expected(id)));
            }
            let m = p
                .query_one(
                    &format!(
                        "SELECT count(*), count(*) FILTER (WHERE NOT consumed) FROM {}",
                        giong_durable::postgres::MESSAGES
                    ),
                    &[],
                )
                .await
                .unwrap();
            let (sent, unmarked) = (m.get::<i64>(0).unwrap(), m.get::<i64>(1).unwrap());
            assert_eq!(sent, workflows() as i64, "one message per workflow");
            eprintln!(
                "postgres: {killed} kills, {} plain steps ran again after a kill, \
                 {unmarked} messages received but left unmarked by a kill",
                attempts - n
            );
        });
        assert!(killed > 0, "no kill landed: the test proved nothing");
    }
}
