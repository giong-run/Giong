//! Load generator for bench/postgres-copy.sh: giong-postgres on one giong
//! worker, one connection.
//!
//!   bench-postgres-copy <url> copy-in <file>          # COPY copy_bench FROM STDIN, the file as data
//!   bench-postgres-copy <url> copy-out                # COPY copy_bench TO STDOUT, thrown away
//!   bench-postgres-copy <url> insert <file> <rows> <rows-per-statement> <tasks>
//!                                                     # the file's first <rows> rows, multi-row INSERT
//!   bench-postgres-copy <url> query <point|list|insert> <count> <tasks>
//!                                                     # statements back to back on one connection
//!
//! Prints `secs=<wall> bytes=<data> rows=<rows> cpu_s=<user+system> rss_mib=<peak RSS>`.
//!
//! `SPIN_BEFORE_PARK_US=<n>` runs the worker with `Builder::spin_before_park` of n
//! microseconds (default: off, as `giong::block_on`). `GATHER_ANSWERS=1` turns on
//! `Config::gather_answers` (default: off).

use std::rc::Rc;
use std::time::{Instant, SystemTime};

use giong_postgres::{Client, Config, ToSql};

/// CPU time this process has used, in seconds (user + system).
fn cpu_secs() -> f64 {
    // SAFETY: getrusage writes the struct it is given.
    let ru = unsafe {
        let mut ru = std::mem::zeroed::<libc::rusage>();
        libc::getrusage(libc::RUSAGE_SELF, &mut ru);
        ru
    };
    let t = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6;
    t(ru.ru_utime) + t(ru.ru_stime)
}

/// The peak resident set, in MiB.
fn peak_rss_mib() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    let kib: f64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    kib / 1024.0
}

const CHUNK: usize = 256 * 1024;

async fn copy_in(client: &mut Client, path: &str) -> (u64, u64) {
    let file = giong::fs::File::open(path).await.unwrap();
    let mut copy = client.copy_in("COPY copy_bench FROM STDIN").await.unwrap();
    let mut buf = Vec::with_capacity(CHUNK);
    let mut offset = 0u64;
    loop {
        let (n, b) = file.read_at(buf, offset).await;
        buf = b;
        let n = n.unwrap();
        if n == 0 {
            break;
        }
        copy.send(&buf[..n]).await.unwrap();
        offset += n as u64;
        buf.clear();
    }
    let rows = copy.finish().await.unwrap();
    (offset, rows)
}

async fn copy_out(client: &Client) -> (u64, u64) {
    let mut out = client.copy_out("COPY copy_bench TO STDOUT").await.unwrap();
    let mut bytes = 0u64;
    while let Some(chunk) = out.chunk().await.unwrap() {
        bytes += chunk.len() as u64;
    }
    (bytes, out.rows().unwrap())
}

/// One row of the data file, as INSERT parameters.
struct Rec {
    id: i64,
    name: String,
    email: String,
    score: f64,
    created: String,
}

async fn insert(client: Rc<Client>, path: &str, rows: usize, per: usize, tasks: usize) -> (u64, u64) {
    let text = std::fs::read_to_string(path).unwrap();
    let mut recs = Vec::with_capacity(rows);
    let mut bytes = 0u64;
    for line in text.lines().take(rows) {
        bytes += line.len() as u64 + 1;
        let f: Vec<&str> = line.split('\t').collect();
        recs.push(Rec {
            id: f[0].parse().unwrap(),
            name: f[1].to_owned(),
            email: f[2].to_owned(),
            score: f[3].parse().unwrap(),
            created: f[4].to_owned(),
        });
    }
    let recs = Rc::new(recs);
    let mut sql = String::from("INSERT INTO copy_bench (id, name, email, score, created) VALUES ");
    for r in 0..per {
        if r > 0 {
            sql.push(',');
        }
        let b = r * 5;
        sql.push_str(&format!("(${}, ${}, ${}, ${}, ${}::timestamptz)", b + 1, b + 2, b + 3, b + 4, b + 5));
    }
    let sql: Rc<str> = sql.into();
    let batches = recs.len() / per;
    let next = Rc::new(std::cell::Cell::new(0usize));
    let mut handles = Vec::new();
    for _ in 0..tasks {
        let (client, recs, sql, next) = (client.clone(), recs.clone(), sql.clone(), next.clone());
        handles.push(giong::spawn(async move {
            let mut done = 0u64;
            loop {
                let i = next.get();
                if i >= batches {
                    break;
                }
                next.set(i + 1);
                let batch = &recs[i * per..(i + 1) * per];
                let mut params: Vec<&dyn ToSql> = Vec::with_capacity(per * 5);
                for r in batch {
                    params.push(&r.id);
                    params.push(&r.name);
                    params.push(&r.email);
                    params.push(&r.score);
                    params.push(&r.created);
                }
                done += client.execute(&sql, &params).await.unwrap();
            }
            done
        }));
    }
    let mut total = 0;
    for h in handles {
        total += h.await.unwrap();
    }
    (bytes * (batches * per) as u64 / rows as u64, total)
}

async fn query(client: Rc<Client>, kind: &str, count: usize, tasks: usize) -> (u64, u64) {
    let sql: &'static str = match kind {
        "point" => "SELECT id, name, email, created_at FROM bench_users WHERE id = $1",
        "list" => "SELECT id, name, email, created_at FROM bench_users WHERE id > $1 ORDER BY id LIMIT 100",
        "insert" => "INSERT INTO bench_inserts (name, email) VALUES ($1, $2)",
        _ => panic!("point, list or insert"),
    };
    let next = Rc::new(std::cell::Cell::new(0usize));
    let mut handles = Vec::new();
    for _ in 0..tasks {
        let (client, next) = (client.clone(), next.clone());
        handles.push(giong::spawn(async move {
            let mut sum = 0u64;
            loop {
                let i = next.get();
                if i >= count {
                    break;
                }
                next.set(i + 1);
                let id = (i % 9_900) as i64 + 1;
                if sql.starts_with("INSERT") {
                    sum += client.execute(sql, &[&"user", &"user@example.com"]).await.unwrap();
                    continue;
                }
                for row in client.query(sql, &[&id]).await.unwrap() {
                    let id: i64 = row.get(0).unwrap();
                    let name: &str = row.get(1).unwrap();
                    let email: &str = row.get(2).unwrap();
                    let at: SystemTime = row.get(3).unwrap();
                    sum += id as u64 + (name.len() + email.len()) as u64 + (at > SystemTime::UNIX_EPOCH) as u64;
                }
            }
            sum
        }));
    }
    let mut sum = 0u64;
    for h in handles {
        sum = sum.wrapping_add(h.await.unwrap());
    }
    std::hint::black_box(sum);
    (0, count as u64)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let config = Config::from_url(&args[1])
        .unwrap()
        .statement_timeout(None)
        .gather_answers(std::env::var("GATHER_ANSWERS").is_ok_and(|v| v == "1"));
    let mode = args[2].clone();
    let spin: u64 = std::env::var("SPIN_BEFORE_PARK_US")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut builder = giong::Builder::new();
    if spin > 0 {
        builder = builder.spin_before_park(std::time::Duration::from_micros(spin));
    }
    let run = builder.block_on(async move {
        let mut client = Client::connect(&config).await.unwrap();
        // Warm up the connection and the statement cache outside the timing.
        client.query("SELECT 1", &[]).await.unwrap();
        let cpu0 = cpu_secs();
        let t0 = Instant::now();
        let (bytes, rows) = match mode.as_str() {
            "copy-in" => copy_in(&mut client, &args[3]).await,
            "copy-out" => copy_out(&client).await,
            "insert" => {
                let n = |i: usize| args[i].parse().unwrap();
                insert(Rc::new(client), &args[3], n(4), n(5), n(6)).await
            }
            "query" => query(Rc::new(client), &args[3], args[4].parse().unwrap(), args[5].parse().unwrap()).await,
            _ => panic!("copy-in, copy-out, insert or query"),
        };
        let secs = t0.elapsed().as_secs_f64();
        println!(
            "secs={secs:.3} bytes={bytes} rows={rows} cpu_s={:.4} rss_mib={:.1}",
            cpu_secs() - cpu0,
            peak_rss_mib()
        );
    });
    run.unwrap();
}
