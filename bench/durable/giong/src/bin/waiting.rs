//! What many workflows cost while they wait for a message, and what those
//! that finished cost until they are forgotten.
//!
//! `waiting --journal file|pg|memory --n 100000 --secs 30` starts `--n`
//! workflows on one worker, each of which waits in `recv` for up to an hour,
//! and prints one JSON line: the process's memory and CPU time while they
//! wait, how late a timer of 10 ms then fires at worst, and what it takes to
//! send each its message and see it finish. `--poll-ms` is the engine's
//! `poll` (1,000 unless given), of which only `pg` makes use, and `--server`
//! the process id of the PostgreSQL server whose CPU time is counted as well.

use std::time::{Duration, Instant};

use giong_durable::file::FileJournal;
use giong_durable::postgres::{PgJournal, INBOX, STEPS, WORKERS, WORKFLOWS};
use giong_durable::{Durable, Journal, MemoryJournal, Run};
use giong_postgres::{Config, Pool};

const HOUR: Duration = Duration::from_secs(3600);

/// The parent of process `pid` and the CPU time it has used, to 10 ms.
fn process(pid: &str) -> Option<(u32, Duration)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = stat[stat.rfind(')')? + 2..].split(' ').collect();
    let ticks: u64 = fields[11].parse::<u64>().ok()? + fields[12].parse::<u64>().ok()?;
    Some((fields[1].parse().ok()?, Duration::from_millis(ticks * 10)))
}

/// The CPU time this process has used.
fn cpu() -> Duration {
    process("self").unwrap().1
}

/// The CPU time the processes of the PostgreSQL server `postmaster` have used.
fn server_cpu(postmaster: u32) -> Duration {
    let mut sum = Duration::ZERO;
    for entry in std::fs::read_dir("/proc").unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        match process(&name) {
            Some((parent, used)) if pid == postmaster || parent == postmaster => sum += used,
            _ => {}
        }
    }
    sum
}

/// The process's memory that is its own, in bytes.
fn resident() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("RssAnon:")).unwrap();
    line.split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u64>()
        .unwrap()
        << 10
}

/// What the program has allocated and not freed, in bytes: `resident` less
/// what the allocator keeps for later.
fn allocated() -> u64 {
    // SAFETY: only reads the allocator's own counts.
    let m = unsafe { libc::mallinfo2() };
    (m.uordblks + m.hblkhd) as u64
}

async fn measure<J: Journal>(
    name: &str,
    journal: J,
    (n, secs, poll): (u64, u64, Duration),
    server: u32,
) {
    let (before, before_allocated) = (resident(), allocated());
    let d = Durable::builder(journal)
        .poll(poll)
        .workflow("w", async |run: &mut Run<J>, _: u64| {
            let v: Option<u64> = run.recv("v", HOUR).await?;
            Ok(v.unwrap())
        })
        .open()
        .await
        .unwrap();
    // The starts and messages of up to 1,000 at a time are on their way.
    async fn each<F: std::future::Future<Output = ()> + 'static>(n: u64, f: impl Fn(u64) -> F) {
        let mut all = std::collections::VecDeque::new();
        for id in 0..n {
            all.push_back(giong::spawn(f(id)));
            if all.len() == 1000 {
                all.pop_front().unwrap().await.unwrap();
            }
        }
        for t in all {
            t.await.unwrap();
        }
    }
    let (t, c) = (Instant::now(), cpu());
    each(n, |id| {
        let d = d.clone();
        async move {
            d.start("w", id, &id).await.unwrap();
        }
    })
    .await;
    // The last deadlines are recorded.
    giong::time::sleep(Duration::from_secs(2)).await;
    let (started, start_cpu) = (t.elapsed() - Duration::from_secs(2), cpu() - c);
    let waiting = resident() - before;

    let used = |c: Duration| c.as_secs_f64() * 100.0 / secs as f64;
    let (t, c, s, mut late) = (Instant::now(), cpu(), server_cpu(server), Duration::ZERO);
    while t.elapsed() < Duration::from_secs(secs) {
        let t = Instant::now();
        giong::time::sleep(Duration::from_millis(10)).await;
        late = late.max(t.elapsed() - Duration::from_millis(10));
    }
    let (wait_cpu, wait_server) = (used(cpu() - c), used(server_cpu(server) - s));
    assert_eq!(d.running() as u64, n);

    let (t, c) = (Instant::now(), cpu());
    each(n, |id| {
        let d = d.clone();
        async move {
            d.send("w", id, "v", &id).await.unwrap();
            assert_eq!(d.call::<_, u64>("w", id, &id).await.unwrap(), id);
        }
    })
    .await;
    let (finished, finish_cpu) = (t.elapsed(), cpu() - c);
    let kept = allocated().saturating_sub(before_allocated);
    let per = |bytes: u64| bytes / n.max(1);
    let us = |d: Duration| d.as_secs_f64() * 1e6 / n.max(1) as f64;
    println!(
        "{{\"system\":\"giong\",\"journal\":\"{name}\",\"n\":{n},\"secs\":{secs},\"poll_ms\":{},\
         \"start_s\":{:.2},\"start_cpu_us\":{:.1},\"bytes_waiting\":{},\"waiting_cpu_pct\":{:.2},\
         \"waiting_server_cpu_pct\":{:.2},\"timer_late_ms\":{:.1},\"finish_s\":{:.2},\"finish_cpu_us\":{:.1},\"bytes_finished\":{}}}",
        poll.as_millis(),
        started.as_secs_f64(),
        us(start_cpu),
        per(waiting),
        wait_cpu,
        wait_server,
        late.as_secs_f64() * 1e3,
        finished.as_secs_f64(),
        us(finish_cpu),
        per(kept),
    );
    d.shutdown(Duration::ZERO).await.unwrap();
}

fn main() {
    let (mut journal, mut n, mut secs, mut poll) = ("memory".to_owned(), 100_000, 30, 1000);
    let mut pg = "postgres://postgres@127.0.0.1:5433/postgres".to_owned();
    let (mut dir, mut server) = (".".to_owned(), 0);
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().unwrap_or_else(|| panic!("{k} needs a value"));
        match k.as_str() {
            "--journal" => journal = v,
            "--n" => n = v.parse().unwrap(),
            "--secs" => secs = v.parse().unwrap(),
            "--poll-ms" => poll = v.parse().unwrap(),
            "--pg" => pg = v,
            "--dir" => dir = v,
            "--server" => server = v.parse().unwrap(),
            _ => panic!("unknown option {k}"),
        }
    }
    let how = (n, secs, Duration::from_millis(poll));
    giong::block_on(async {
        match &*journal {
            "memory" => measure("memory", MemoryJournal::default(), how, server).await,
            "file" => {
                let name = format!("durable-waiting-{}.journal", std::process::id());
                let path = std::path::Path::new(&dir).join(name);
                measure("file", FileJournal::open(&path).unwrap(), how, server).await;
                std::fs::remove_file(&path).unwrap();
                let _ = std::fs::remove_file(path.with_extension("journal.lock"));
            }
            "pg" => {
                let pool = Pool::new(Config::from_url(&pg).unwrap(), 8);
                PgJournal::migrate(&pool).await.unwrap();
                pool.batch_execute(&format!(
                    "TRUNCATE {WORKFLOWS}, {STEPS}, {INBOX}, {WORKERS}"
                ))
                .await
                .unwrap();
                // Puts its own rows back.
                PgJournal::migrate(&pool).await.unwrap();
                measure("pg", PgJournal::new(pool), how, server).await;
            }
            other => panic!("unknown journal {other}"),
        }
    });
}
