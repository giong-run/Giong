//! The durable-workflow benchmark on DBOS Transact for Rust.
//!
//! The same command line and output line as `../giong`: `--conc` clients, each
//! running 5-step workflows back to back for `--secs` seconds after
//! `--warmup` seconds. DBOS runs with its defaults, but for the pool: a
//! connection per client and four more, as giong's side has.
//!
//! - `--steps plain`: each step computes `v + 1`;
//! - `--steps tx`: each step runs `UPDATE accounts SET balance = balance + 1
//!   WHERE id = $1` on a pool of the application's. The crate has no
//!   transactional steps (0.7.0): the step commits, then DBOS records it.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use dbos::{Config, DBOS};
use sqlx::postgres::{PgPool, PgPoolOptions};

const STEP_NAMES: [&str; 5] = ["validate", "reserve", "charge", "ship", "notify"];
const ACCOUNTS: i32 = 10_000;

struct Work {
    nsteps: u32,
    tx: bool,
    pool: PgPool,
}

static WORK: OnceLock<Work> = OnceLock::new();

fn account(id: u64, step: u32) -> i32 {
    ((id.wrapping_mul(2654435761) + step as u64) % ACCOUNTS as u64) as i32
}

async fn app_tx(pool: &PgPool, account: i32) -> dbos::Result<u64> {
    let mut tx = pool.begin().await.unwrap();
    let balance: i64 = sqlx::query_scalar(
        "UPDATE accounts SET balance = balance + 1 WHERE id = $1 RETURNING balance",
    )
    .bind(account)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    Ok(balance as u64)
}

async fn workflow(id: u64) -> dbos::Result<u64> {
    let work = WORK.get().unwrap();
    let mut v = id;
    for s in 0..work.nsteps {
        let name = STEP_NAMES[s as usize % STEP_NAMES.len()];
        v = if work.tx {
            dbos::step(name, move || app_tx(&work.pool, account(id, s))).await?
        } else {
            dbos::step(name, move || async move { Ok(v + 1) }).await?
        };
    }
    Ok(v)
}

struct Args {
    steps: String,
    nsteps: u32,
    conc: usize,
    secs: u64,
    warmup: u64,
    workers: usize,
    pg: String,
    sys: String,
}

fn args() -> Args {
    let mut a = Args {
        steps: "plain".into(),
        nsteps: 5,
        conc: 1,
        secs: 10,
        warmup: 2,
        workers: 2,
        pg: "postgres://postgres@127.0.0.1:5433/postgres".into(),
        sys: "postgres://postgres@127.0.0.1:5433/dbos_sys".into(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().unwrap_or_else(|| panic!("{k} needs a value"));
        match k.as_str() {
            "--steps" => a.steps = v,
            "--nsteps" => a.nsteps = v.parse().unwrap(),
            "--conc" => a.conc = v.parse().unwrap(),
            "--secs" => a.secs = v.parse().unwrap(),
            "--warmup" => a.warmup = v.parse().unwrap(),
            "--workers" => a.workers = v.parse().unwrap(),
            "--pg" => a.pg = v,
            "--sys" => a.sys = v,
            _ => panic!("unknown option {k}"),
        }
    }
    a
}

async fn run(a: &Args) -> Vec<u32> {
    let conns = a.conc as u32 + 4;
    let pool = PgPoolOptions::new()
        .max_connections(conns)
        .connect(&a.pg)
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS accounts (id INT PRIMARY KEY, balance BIGINT NOT NULL);
         INSERT INTO accounts SELECT g, 0 FROM generate_series(0, 9999) g ON CONFLICT DO NOTHING;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let work = Work {
        nsteps: a.nsteps,
        tx: a.steps == "tx",
        pool,
    };
    assert!(WORK.set(work).is_ok());

    let dbos = DBOS::new(Config {
        app_version: Some("1".to_owned()),
        max_connections: conns,
        ..Config::new("durable-bench", a.sys.as_str())
    });
    let workflow = dbos.register_workflow("w", workflow).unwrap();
    dbos.launch().await.unwrap();

    let warm_end = Instant::now() + Duration::from_secs(a.warmup);
    let end = warm_end + Duration::from_secs(a.secs);
    let mut clients = Vec::new();
    for c in 0..a.conc {
        let workflow = workflow.clone();
        clients.push(tokio::spawn(async move {
            let mut lat = Vec::new();
            let mut id = (c as u64) << 28;
            loop {
                let t = Instant::now();
                if t >= end {
                    return lat;
                }
                workflow.run(id).await.unwrap();
                id += 1;
                let done = Instant::now();
                if t >= warm_end && done <= end {
                    lat.push(done.duration_since(t).as_micros() as u32);
                }
            }
        }));
    }
    let mut lat = Vec::new();
    for c in clients {
        lat.extend(c.await.unwrap());
    }
    dbos.shutdown().await;
    lat
}

fn main() {
    let a = args();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(a.workers)
        .enable_all()
        .build()
        .unwrap();
    let mut lat = rt.block_on(run(&a));
    lat.sort_unstable();
    let pct = |p: f64| lat.get(((lat.len().max(1) - 1) as f64 * p) as usize).copied().unwrap_or(0);
    println!(
        "{{\"system\":\"dbos-rs\",\"journal\":\"dbos-0.7.0\",\"steps\":\"{}\",\"nsteps\":{},\"conc\":{},\"workers\":{},\"secs\":{},\"workflows\":{},\"wf_per_s\":{:.1},\"p50_us\":{},\"p90_us\":{},\"p99_us\":{}}}",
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
