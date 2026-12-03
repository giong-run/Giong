//! `durable-journal-bench <file|sqlite> <dir> <conc> <secs>`: `conc` tasks
//! on one giong worker run 5-step workflows (plain steps, `v + 1`) back to
//! back for `secs` seconds after one second of warm-up, on the journal at
//! `dir`. Prints one tab-separated line: journal, conc, workflows/s, p50 and
//! p99 workflow latency in µs, commits per workflow, CPU time per workflow
//! in µs (this process: the worker and, for SQLite, its blocking threads).
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use giong_durable::file::FileJournal;
use giong_durable::sqlite::SqliteJournal;
use giong_durable::{Durable, GroupStats, Journal};

const STEPS: [&str; 5] = ["a", "b", "c", "d", "e"];

fn cpu() -> Duration {
    let s = std::fs::read_to_string("/proc/self/stat").unwrap();
    let f: Vec<&str> = s.rsplit(')').next().unwrap().split_whitespace().collect();
    // utime and stime, fields 14 and 15, in clock ticks (100 per second).
    let ticks: u64 = f[11].parse::<u64>().unwrap() + f[12].parse::<u64>().unwrap();
    Duration::from_millis(ticks * 10)
}

async fn run<J: Journal>(
    d: Durable<J>,
    stats: impl Fn(&J) -> GroupStats,
    conc: usize,
    secs: u64,
) -> String {
    let next = Rc::new(Cell::new(0u64));
    let lat = Rc::new(RefCell::new(Vec::new()));
    let measuring = Rc::new(Cell::new(false));
    let stop = Rc::new(Cell::new(false));
    let mut tasks = Vec::new();
    for _ in 0..conc {
        let (d, next, lat, measuring, stop) = (
            d.clone(),
            next.clone(),
            lat.clone(),
            measuring.clone(),
            stop.clone(),
        );
        tasks.push(giong::spawn(async move {
            while !stop.get() {
                let id = next.get();
                next.set(id + 1);
                let t = Instant::now();
                let mut run = d.start(id, &id).await.unwrap();
                let mut v = id;
                for name in STEPS {
                    v = run.step(name, || async move { v + 1 }).await.unwrap();
                }
                run.finish(v).await.unwrap();
                if measuring.get() {
                    lat.borrow_mut().push(t.elapsed().as_micros() as u64);
                }
            }
        }));
    }
    giong::time::sleep(Duration::from_secs(1)).await;
    measuring.set(true);
    let (c0, s0, t0) = (cpu(), stats(d.journal()), Instant::now());
    giong::time::sleep(Duration::from_secs(secs)).await;
    measuring.set(false);
    let (c1, s1, el) = (cpu(), stats(d.journal()), t0.elapsed());
    stop.set(true);
    for t in tasks {
        t.await.unwrap();
    }
    let mut l = lat.borrow_mut();
    l.sort_unstable();
    let n = l.len().max(1);
    format!(
        "{conc}\t{:.0}\t{}\t{}\t{:.3}\t{:.0}",
        n as f64 / el.as_secs_f64(),
        l[n / 2],
        l[n * 99 / 100],
        (s1.commits - s0.commits) as f64 / n as f64,
        (c1 - c0).as_micros() as f64 / n as f64
    )
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (kind, dir, conc, secs) = (&a[1], &a[2], a[3].parse().unwrap(), a[4].parse().unwrap());
    let line = giong::block_on(async {
        if kind == "file" {
            let d = Durable::new(FileJournal::open(format!("{dir}/journal.log")).unwrap());
            run(d, FileJournal::stats, conc, secs).await
        } else {
            let d = Durable::new(SqliteJournal::open(format!("{dir}/journal.db")).unwrap());
            run(d, SqliteJournal::stats, conc, secs).await
        }
    });
    println!("{kind}\t{line}");
}
