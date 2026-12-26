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
//! `--journal none` runs the same steps with no journal (the baseline);
//! `pg` journals into PostgreSQL (a `tx` step's record commits in the step's
//! own transaction, the start's in the first step's); `pg-notify` is `pg` with
//! `PgJournal::with_notifications`, so that each finish is also told to the
//! other processes; `file` journals into one new log file per worker in the
//! directory `--dir` (a `tx` step then commits first and is recorded after).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use giong_durable::file::FileJournal;
use giong_durable::postgres::{PgJournal, INBOX, STEPS, WORKERS, WORKFLOWS};
use giong_durable::{Durable, Failure, Journal, Run};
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
        dir: ".".into(),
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

/// Plain steps, on any journal.
async fn plain<J: Journal>(run: &mut Run<J>, id: u64, nsteps: u32) -> Result<u64, Failure> {
    let mut v = id;
    for s in 0..nsteps {
        let name = STEP_NAMES[s as usize % STEP_NAMES.len()];
        v = run.step(name, async |_| Ok(v + 1)).await?;
    }
    Ok(v)
}

/// Steps that write to the application's tables, whose records commit with
/// what they write.
async fn tx(run: &mut Run<PgJournal>, id: u64, nsteps: u32) -> Result<u64, Failure> {
    let mut v = id;
    for s in 0..nsteps {
        let name = STEP_NAMES[s as usize % STEP_NAMES.len()];
        let account = account(id, s);
        v = run
            .tx_step(name, async |tx| {
                let row = tx
                    .query_one(
                        "UPDATE accounts SET balance = balance + 1 WHERE id = $1 RETURNING balance",
                        &[&account],
                    )
                    .await?;
                Ok(row.get::<i64>(0)? as u64)
            })
            .await?;
    }
    Ok(v)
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
    Pg(Durable<PgJournal>),
    File(Durable<FileJournal>, PathBuf),
}

/// A new file, for this process and worker only.
async fn file(a: &Args, pool: &Pool, worker: usize) -> J {
    let name = format!("durable-bench-{}-{worker}.journal", std::process::id());
    let path = Path::new(&a.dir).join(name);
    let b = Durable::builder(FileJournal::open(&path).unwrap());
    let (nsteps, pool) = (a.nsteps, pool.clone());
    let b = if a.steps == "tx" {
        b.workflow("w", async move |run: &mut Run<FileJournal>, id: u64| {
            let mut v = id;
            for s in 0..nsteps {
                let name = STEP_NAMES[s as usize % STEP_NAMES.len()];
                v = run
                    .step(name, async |_| Ok(app_tx(&pool, account(id, s)).await))
                    .await?;
            }
            Ok(v)
        })
    } else {
        b.workflow("w", async move |run: &mut Run<FileJournal>, id: u64| {
            plain(run, id, nsteps).await
        })
    };
    J::File(b.open().await.unwrap(), path)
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
                 TRUNCATE {WORKFLOWS}, {STEPS}, {INBOX}, {WORKERS};",
                ACCOUNTS - 1
            ))
            .await
            .unwrap();
            // Puts its own rows back.
            PgJournal::migrate(&pool).await.unwrap();
        }
    });

    let out: Arc<Mutex<Vec<Vec<u32>>>> = Arc::new(Mutex::new(Vec::new()));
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
                "pg" | "pg-notify" => {
                    let mut journal = PgJournal::new(pool.clone());
                    if a.journal == "pg-notify" {
                        journal = journal.with_notifications();
                    }
                    let nsteps = a.nsteps;
                    let b = Durable::builder(journal);
                    let b = if a.steps == "tx" {
                        b.workflow("w", async move |run: &mut Run<PgJournal>, id: u64| {
                            tx(run, id, nsteps).await
                        })
                    } else {
                        b.workflow("w", async move |run: &mut Run<PgJournal>, id: u64| {
                            plain(run, id, nsteps).await
                        })
                    };
                    J::Pg(b.open().await.unwrap())
                }
                "file" => file(&a, &pool, w).await,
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
                            J::Pg(d) => {
                                d.call::<_, u64>("w", id, &id).await.unwrap();
                            }
                            J::File(d, _) => {
                                d.call::<_, u64>("w", id, &id).await.unwrap();
                            }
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
            match &*j {
                J::None => {}
                J::Pg(d) => d.shutdown(Duration::ZERO).await.unwrap(),
                J::File(d, path) => {
                    d.shutdown(Duration::ZERO).await.unwrap();
                    std::fs::remove_file(path).unwrap();
                    let _ = std::fs::remove_file(path.with_extension("journal.lock"));
                }
            }
            out.lock().unwrap().push(lat.take());
        }
    })
    .unwrap();

    let outs = out.lock().unwrap();
    let mut lat: Vec<u32> = outs.iter().flatten().copied().collect();
    lat.sort_unstable();
    let pct = |p: f64| {
        if lat.is_empty() {
            0
        } else {
            lat[((lat.len() - 1) as f64 * p) as usize]
        }
    };
    println!(
        "{{\"system\":\"giong\",\"journal\":\"{}\",\"steps\":\"{}\",\"nsteps\":{},\"conc\":{},\"workers\":{},\"secs\":{},\"workflows\":{},\"wf_per_s\":{:.1},\"p50_us\":{},\"p90_us\":{},\"p99_us\":{}}}",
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
        pct(0.99)
    );
}
