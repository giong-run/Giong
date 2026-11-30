//! The durable-workflow benchmark, giong side.
//!
//! Runs `--conc` clients, each starting workflows back to back for
//! `--secs` seconds after `--warmup` seconds, and prints one JSON line:
//! workflows per second and workflow latency percentiles. CPU is measured
//! from outside by `measure.py`, the same way for every system.
//!
//! A workflow is a start, `--nsteps` steps and a finish:
//! - `--steps plain`: each step computes `v + 1` (the durability cost alone);
//! - `--steps tx`: each step runs `UPDATE accounts SET balance = balance + 1
//!   WHERE id = $1` in its own PostgreSQL transaction.
//!
//! `--journal none` runs the same steps with no journal (the baseline),
//! `sqlite` journals into one SQLite file per worker (a `tx` step's record is
//! a separate SQLite commit after the PostgreSQL one), `pg` journals into
//! PostgreSQL (a `tx` step's record commits in the step's own transaction),
//! `pg-notify` and `pg-fold-notify` are `pg` and `pg-fold` with
//! `PgJournal::with_notifications`: each finish also sends a `pg_notify`.
//! `pg-fold` also folds the start and finish records into the first and last
//! steps' transactions (`tx` steps only).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use giong_durable::postgres::{PgJournal, TABLE};
use giong_durable::sqlite::SqliteJournal;
use giong_durable::{Durable, GroupStats, Journal};
use giong_postgres::{Config, Pool};

#[derive(Clone)]
struct Args {
    journal: String,
    steps: String,
    nsteps: u32,
    conc: usize,
    secs: u64,
    warmup: u64,
    workers: usize,
    pg: String,
    dir: String,
}

fn args() -> Args {
    let mut a = Args {
        journal: "none".into(),
        steps: "plain".into(),
        nsteps: 5,
        conc: 1,
        secs: 10,
        warmup: 2,
        workers: 2,
        pg: "postgres://postgres@127.0.0.1:5433/postgres".into(),
        dir: "/home/user/durable-journal".into(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().unwrap_or_else(|| panic!("{k} needs a value"));
        match k.as_str() {
            "--journal" => a.journal = v,
            "--steps" => a.steps = v,
            "--nsteps" => a.nsteps = v.parse().unwrap(),
            "--conc" => a.conc = v.parse().unwrap(),
            "--secs" => a.secs = v.parse().unwrap(),
            "--warmup" => a.warmup = v.parse().unwrap(),
            "--workers" => a.workers = v.parse().unwrap(),
            "--pg" => a.pg = v,
            "--dir" => a.dir = v,
            _ => panic!("unknown option {k}"),
        }
    }
    a
}

const ACCOUNTS: i32 = 10_000;

async fn app_tx(pool: &Pool, account: i32) -> u64 {
    let mut c = pool.get().await.unwrap();
    let tx = c.transaction().await.unwrap();
    let row = tx
        .query_one(
            "UPDATE accounts SET balance = balance + 1 WHERE id = $1 RETURNING balance",
            &[&account],
        )
        .await
        .unwrap();
    let b = row.get::<i64>(0).unwrap() as u64;
    tx.commit().await.unwrap();
    b
}

fn account(id: u64, step: u32) -> i32 {
    ((id.wrapping_mul(2654435761) + step as u64) % ACCOUNTS as u64) as i32
}

/// One workflow, any journal: plain steps, or tx steps whose record is
/// written after the application's own transaction.
async fn workflow<J: Journal>(d: &Durable<J>, pool: &Pool, a: &Args, id: u64) {
    let mut run = d.start(id, &id).await.unwrap();
    let mut v = id;
    for s in 0..a.nsteps {
        let name = STEP_NAMES[s as usize % STEP_NAMES.len()];
        v = if a.steps == "tx" {
            run.step(name, || app_tx(pool, account(id, s)))
                .await
                .unwrap()
        } else {
            run.step(name, || async move { v + 1 }).await.unwrap()
        };
    }
    run.finish(v).await.unwrap();
}

/// tx steps on the PostgreSQL journal: the record commits in the step's
/// transaction.
fn update<'t>(
    tx: &'t giong_postgres::Transaction<'t>,
    acct: i32,
) -> giong_durable::postgres::TxFuture<'t, u64> {
    Box::pin(async move {
        let row = tx
            .query_one(
                "UPDATE accounts SET balance = balance + 1 WHERE id = $1 RETURNING balance",
                &[&acct],
            )
            .await?;
        row.get::<i64>(0).map(|b| b as u64)
    })
}

async fn workflow_pg_tx(d: &Durable<PgJournal>, a: &Args, id: u64) {
    // `pg-fold`: the start record rides in the first step's transaction and
    // the finish in the last one's (start_deferred + tx_finish).
    let fold = a.journal.starts_with("pg-fold");
    let mut run = if fold {
        d.start_deferred(id, &id)
    } else {
        d.start(id, &id).await.unwrap()
    };
    let mut v = id;
    for s in 0..a.nsteps {
        let name = STEP_NAMES[s as usize % STEP_NAMES.len()];
        if fold && s + 1 == a.nsteps {
            let acct = account(id, s);
            run.tx_finish(name, move |tx| update(tx, acct))
                .await
                .unwrap();
            return;
        }
        let acct = account(id, s);
        v = run.tx_step(name, move |tx| update(tx, acct)).await.unwrap();
    }
    run.finish(v).await.unwrap();
}

/// The same work with no journal.
async fn workflow_none(pool: &Pool, a: &Args, id: u64) -> u64 {
    let mut v = id;
    for s in 0..a.nsteps {
        v = if a.steps == "tx" {
            app_tx(pool, account(id, s)).await
        } else {
            std::hint::black_box(v + 1)
        };
    }
    v
}

const STEP_NAMES: [&str; 5] = ["validate", "reserve", "charge", "ship", "notify"];

enum J {
    None,
    Sqlite(Durable<SqliteJournal>),
    Pg(Durable<PgJournal>),
}

impl J {
    fn stats(&self) -> GroupStats {
        match self {
            J::None => GroupStats::default(),
            J::Sqlite(d) => d.journal().stats(),
            J::Pg(d) => d.journal().stats(),
        }
    }
}

struct Out {
    lat_us: Vec<u32>,
    stats: GroupStats,
}

fn main() {
    let a = args();
    // Setup on one thread: the application table and an empty journal.
    giong::block_on({
        let a = a.clone();
        async move {
            let pool = Pool::new(Config::from_url(&a.pg).unwrap(), 2);
            PgJournal::migrate(&pool).await.unwrap();
            pool.batch_execute(&format!(
                "CREATE TABLE IF NOT EXISTS accounts (id INT PRIMARY KEY, balance BIGINT NOT NULL);
                 INSERT INTO accounts SELECT g, 0 FROM generate_series(0, {}) g ON CONFLICT DO NOTHING;
                 TRUNCATE {TABLE};",
                ACCOUNTS - 1
            ))
            .await
            .unwrap();
        }
    });
    let _ = std::fs::remove_dir_all(&a.dir);
    std::fs::create_dir_all(&a.dir).unwrap();

    let out: Arc<Mutex<Vec<Out>>> = Arc::new(Mutex::new(Vec::new()));
    let start = Instant::now();
    let warm_end = start + Duration::from_secs(a.warmup);
    let end = warm_end + Duration::from_secs(a.secs);
    let rt = giong::Builder::new().workers(a.workers).build().unwrap();
    let (a2, out2) = (a.clone(), out.clone());
    rt.run(move |w| {
        let a = a2.clone();
        let out = out2.clone();
        async move {
            let clients = (0..a.conc).filter(|c| c % a.workers == w).count();
            let pool = Pool::new(Config::from_url(&a.pg).unwrap(), clients + 2);
            let j = Rc::new(match a.journal.as_str() {
                "none" => J::None,
                "sqlite" => J::Sqlite(Durable::new(
                    SqliteJournal::open(format!("{}/journal-{w}.db", a.dir)).unwrap(),
                )),
                "pg" | "pg-fold" => J::Pg(Durable::new(PgJournal::new(pool.clone()))),
                // The same, notifying waiting workflows of each finish.
                "pg-notify" | "pg-fold-notify" => J::Pg(Durable::new(
                    PgJournal::new(pool.clone()).with_notifications(),
                )),
                other => panic!("unknown journal {other}"),
            });
            let lat = Rc::new(RefCell::new(Vec::<u32>::with_capacity(1 << 20)));
            let mut hs = Vec::new();
            for c in 0..clients {
                let (a, j, pool, lat) = (a.clone(), j.clone(), pool.clone(), lat.clone());
                hs.push(giong::spawn(async move {
                    let mut n: u64 = 0;
                    loop {
                        let t = Instant::now();
                        if t >= end {
                            break;
                        }
                        let id = ((w as u64) << 40) | ((c as u64) << 28) | n;
                        n += 1;
                        match &*j {
                            J::None => {
                                std::hint::black_box(workflow_none(&pool, &a, id).await);
                            }
                            J::Sqlite(d) => workflow(d, &pool, &a, id).await,
                            J::Pg(d) if a.steps == "tx" => workflow_pg_tx(d, &a, id).await,
                            J::Pg(d) => workflow(d, &pool, &a, id).await,
                        }
                        let done = Instant::now();
                        if t >= warm_end && done <= end {
                            lat.borrow_mut()
                                .push(done.duration_since(t).as_micros() as u32);
                        }
                        // A zero-step, no-journal workflow never waits: let
                        // the worker's other tasks run.
                        if matches!(&*j, J::None) && a.steps != "tx" {
                            giong::yield_now().await;
                        }
                    }
                }));
            }
            for h in hs {
                h.await.unwrap();
            }
            let lat_us = std::mem::take(&mut *lat.borrow_mut());
            out.lock().unwrap().push(Out {
                lat_us,
                stats: j.stats(),
            });
        }
    })
    .unwrap();

    let outs = out.lock().unwrap();
    let mut lat: Vec<u32> = outs.iter().flat_map(|o| o.lat_us.iter().copied()).collect();
    lat.sort_unstable();
    let pct = |p: f64| {
        if lat.is_empty() {
            0
        } else {
            lat[((lat.len() - 1) as f64 * p) as usize]
        }
    };
    let (commits, entries, max_batch) = outs.iter().fold((0, 0, 0), |(c, e, m), o| {
        (
            c + o.stats.commits,
            e + o.stats.entries,
            m.max(o.stats.max_batch),
        )
    });
    println!(
        "{{\"system\":\"giong\",\"journal\":\"{}\",\"steps\":\"{}\",\"nsteps\":{},\"conc\":{},\"workers\":{},\"secs\":{},\"workflows\":{},\"wf_per_s\":{:.1},\"p50_us\":{},\"p90_us\":{},\"p99_us\":{},\"group_commits\":{},\"group_entries\":{},\"group_max_batch\":{}}}",
        a.journal,
        a.steps,
        a.nsteps,
        a.conc,
        a.workers,
        a.secs,
        lat.len(),
        lat.len() as f64 / a.secs as f64,
        pct(0.5),
        pct(0.9),
        pct(0.99),
        commits,
        entries,
        max_batch
    );
}
