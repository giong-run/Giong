//! Crash injection: processes run workflows, one with a file journal or
//! three that share a database, and are killed with SIGKILL at random
//! moments, again and again, and new ones come. In the end every workflow
//! has finished with the output its steps make, and:
//! - what a transactional step wrote is there exactly once;
//! - a plain step's effect, stored under the step's key, is there once, however
//!   often the step ran;
//! - each message was received once;
//! - a workflow without steps has one output, whoever asks for it.
//!
//! A child is this test binary run again with `GIONG_DURABLE_CRASH_CHILD`
//! set. `GIONG_DURABLE_CRASH_KILLS` is how many kills to aim for (default
//! 40) and `GIONG_DURABLE_CRASH_WORKFLOWS` how many workflows (default 200).
#![cfg(unix)]

mod common;

use std::io::{BufRead, BufReader, Lines};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use giong_durable::{Builder, Failure, Journal, Run};

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn workflows() -> u64 {
    setting("GIONG_DURABLE_CRASH_WORKFLOWS", 200)
}

fn is_child() -> bool {
    std::env::var_os("GIONG_DURABLE_CRASH_CHILD").is_some()
}

/// A small xorshift, seeded from the clock: the kill moments.
struct Rng(u64);
impl Rng {
    fn new() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
            | 1;
        eprintln!("crash seed {seed}");
        Rng(seed)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// What a child prints once its engine is open.
const OPEN: &str = "the engine is open";

/// A child, and what it prints: it cannot go on printing once that is
/// dropped.
struct Life {
    child: Child,
    out: Lines<BufReader<ChildStdout>>,
    at_work: bool,
}

impl Life {
    /// Waits until the child is at work, or has ended.
    fn at_work(&mut self) {
        while !self.at_work {
            let line = self.out.next().and_then(Result::ok);
            self.at_work = line.is_none_or(|l| l.contains(OPEN));
        }
    }
}

/// Kills the children at random moments, and starts another for each, until
/// one ends by itself; then the others may end too. Returns the kills.
fn run_with_kills(case: &str, at_once: usize, env: &[(&str, String)]) -> u64 {
    let exe = std::env::current_exe().unwrap();
    let start = || {
        let mut child = Command::new(&exe)
            .args([case, "--exact", "--nocapture", "--test-threads=1"])
            .env("GIONG_DURABLE_CRASH_CHILD", "1")
            .envs(env.iter().map(|(k, v)| (*k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap()).lines();
        Life {
            child,
            out,
            at_work: false,
        }
    };
    let mut rng = Rng::new();
    let target = setting("GIONG_DURABLE_CRASH_KILLS", 40);
    let deadline = Instant::now() + Duration::from_secs(120 + target);
    let mut kills = 0;
    let mut lives: Vec<Life> = (0..at_once).map(|_| start()).collect();
    loop {
        assert!(Instant::now() < deadline, "the workflows never finished");
        let i = rng.below(at_once as u64) as usize;
        // Most die at work, some while they open the journal.
        if rng.below(8) > 0 {
            lives[i].at_work();
        }
        std::thread::sleep(Duration::from_micros(rng.below(40_000)));
        if let Some(status) = lives[i].child.try_wait().unwrap() {
            assert!(status.success(), "a child failed: {status}");
            break;
        }
        if kills < target {
            lives[i].child.kill().unwrap();
            lives[i].child.wait().unwrap();
            lives[i] = start();
            kills += 1;
            // From here on they may end: see [`finish_all`].
            for life in &mut lives {
                life.child.stdin = None;
            }
        }
    }
    for mut life in lives {
        let status = life.child.wait().unwrap();
        assert!(status.success(), "a child failed: {status}");
    }
    kills
}

/// What the workflow `id` returns, whatever happened on the way.
fn expected(id: u64) -> u64 {
    let own = 3 * id + 1 + 2 + 3;
    if id % 2 == 0 && id + 1 < workflows() {
        own + expected(id + 1)
    } else {
        own
    }
}

/// The workflows' code, but for what depends on the journal: `effect` has an
/// effect outside the journal under a key, and `inside` runs one step.
async fn work<J: Journal>(
    run: &mut Run<J>,
    id: u64,
    effect: impl AsyncFn(String) -> Result<(), Failure>,
    inside: impl AsyncFn(&mut Run<J>, &str, u64) -> Result<u64, Failure>,
) -> Result<u64, Failure> {
    let mut sum = inside(run, "first", id + 1).await?;
    sum += run
        .step("plain", async |key| {
            effect(key.to_owned()).await?;
            giong::time::sleep(Duration::from_millis(id % 3)).await;
            Ok(id + 2)
        })
        .await?;
    run.sleep("rest", Duration::from_millis(id % 5)).await?;
    sum += inside(run, "last", id + 3).await?;
    // Each odd workflow gives its sum to the even one before it.
    if id % 2 == 1 {
        run.send("w", id - 1, "sum", &sum).await?;
    } else if id + 1 < workflows() {
        let wait = Duration::from_secs(100);
        run.start("w", id + 1, &(id + 1)).await?;
        let got: Option<u64> = run.recv("sum", wait).await?;
        let again: Option<u64> = run.recv("sum", Duration::ZERO).await?;
        assert_eq!(again, None, "a message came twice");
        let joined: Option<u64> = run.join("w", id + 1, wait).await?;
        assert_eq!(got, joined);
        sum += got.unwrap();
    }
    Ok(sum)
}

/// How many workflows without steps there are.
fn at_once() -> u64 {
    workflows().div_ceil(2)
}

/// Starts the workflows and waits for them all.
async fn finish_all<J: Journal>(
    builder: Builder<J>,
    effect: impl AsyncFn(String) -> Result<(), Failure> + 'static,
) {
    // Its output says which process ran it.
    let process = std::process::id();
    let builder = builder.workflow("at once", async move |_: &mut Run<J>, _: u64| Ok(process));
    let d = builder.open().await.unwrap();
    let effect = std::rc::Rc::new(effect);
    println!("{OPEN}");
    // The odd ones are started by the even ones, which they send to. A few
    // at a time, so that there are many commits for a kill to fall between.
    let next = std::rc::Rc::new(std::cell::Cell::new(0));
    let calls: Vec<_> = (0..16)
        .map(|_| {
            let (d, next, effect) = (d.clone(), next.clone(), effect.clone());
            giong::spawn(async move {
                while next.get() < workflows() {
                    let id = next.replace(next.get() + 2);
                    let ran: u32 = d.call("at once", id, &id).await.unwrap();
                    effect(format!("at once {id} {ran}")).await.unwrap();
                    assert_eq!(d.call::<_, u64>("w", id, &id).await.unwrap(), expected(id));
                }
            })
        })
        .collect();
    for call in calls {
        call.await.unwrap();
    }
    assert!(d.stuck().is_empty(), "{:?}", d.stuck());
    // A fast one waits for the first kill, or there would be none.
    std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).unwrap();
}

#[test]
fn a_process_killed_at_random_loses_nothing_in_its_file() {
    use giong_durable::file::FileJournal;
    use giong_durable::Durable;
    use std::io::Write;

    if is_child() {
        let dir = std::path::PathBuf::from(std::env::var("GIONG_DURABLE_CRASH_URL").unwrap());
        giong::block_on(async {
            let journal = FileJournal::open(dir.join("journal")).unwrap();
            // One byte for each time a step ran, in a file for each key.
            let effect = async move |key: String| {
                let path = dir.join(key);
                let file = std::fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(path);
                Ok(file.and_then(|mut f| f.write_all(b"x"))?)
            };
            let own = effect.clone();
            let b = Durable::builder(journal).workflow(
                "w",
                async move |run: &mut Run<FileJournal>, id: u64| {
                    let inside = async |run: &mut Run<FileJournal>, name: &str, v: u64| {
                        run.step(name, async |_| Ok(v)).await.map_err(Failure::from)
                    };
                    work(run, id, &own, inside).await
                },
            );
            finish_all(b, effect).await;
        });
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let env = [("GIONG_DURABLE_CRASH_URL", dir.path().display().to_string())];
    let kills = run_with_kills(
        "a_process_killed_at_random_loses_nothing_in_its_file",
        1,
        &env,
    );
    let (mut keys, mut runs, mut outputs) = (0, 0, 0);
    for file in std::fs::read_dir(dir.path()).unwrap() {
        let file = file.unwrap();
        let name = file.file_name().into_string().unwrap();
        if name.starts_with("at once") {
            outputs += 1;
        } else if !name.starts_with("journal") {
            keys += 1;
            runs += file.metadata().unwrap().len();
        }
    }
    eprintln!("{kills} kills, {} plain steps run again", runs - keys);
    assert_eq!(keys, workflows(), "effects of plain steps, by their key");
    assert_eq!(outputs, at_once(), "outputs of workflows without steps");
    assert!(kills > 0);
}

#[cfg(feature = "postgres")]
#[test]
fn processes_killed_at_random_lose_nothing_on_postgres() {
    use giong_durable::postgres::{PgJournal, WORKFLOWS};
    use giong_durable::Durable;
    use giong_postgres::{Config, Pool};

    let pool = |url: &str| Pool::new(Config::from_url(url).unwrap(), 8);
    if is_child() {
        let url = std::env::var("GIONG_DURABLE_CRASH_URL").unwrap();
        let p = pool(&url);
        giong::block_on(async {
            PgJournal::migrate(&p).await.unwrap();
            let outside = p.clone();
            let effect = async move |key: String| {
                // Sent once per run of the step, kept once per key.
                outside
                    .execute(
                        "INSERT INTO plain VALUES ($1, 1) ON CONFLICT (key)
                         DO UPDATE SET runs = plain.runs + 1",
                        &[&key],
                    )
                    .await?;
                Ok(())
            };
            let own = effect.clone();
            let b = Durable::builder(PgJournal::new(p))
                .workflow("w", async move |run: &mut Run<PgJournal>, id: u64| {
                    let inside = async |run: &mut Run<PgJournal>, name: &str, v: u64| {
                        run.tx_step(name, async |tx| {
                            tx.execute(
                                "INSERT INTO inside VALUES ($1, $2)",
                                &[&(id as i64), &name],
                            )
                            .await?;
                            Ok(v)
                        })
                        .await
                        .map_err(Failure::from)
                    };
                    work(run, id, &own, inside).await
                })
                .lease(Duration::from_millis(400))
                .poll(Duration::from_millis(20));
            finish_all(b, effect).await;
        });
        return;
    }
    let Some(admin) = common::pg::url("postgres") else {
        return;
    };
    let name = format!("crash_{}", std::process::id());
    let url = common::pg::url(&name).unwrap();
    giong::block_on(async {
        let a = pool(&admin);
        for sql in ["DROP DATABASE IF EXISTS", "CREATE DATABASE"] {
            a.batch_execute(&format!("{sql} {name}")).await.unwrap();
        }
        pool(&url)
            .batch_execute(
                "CREATE TABLE plain (key TEXT PRIMARY KEY, runs BIGINT);
                 CREATE TABLE inside (id BIGINT, step TEXT)",
            )
            .await
            .unwrap();
    });
    let env = [("GIONG_DURABLE_CRASH_URL", url.clone())];
    let kills = run_with_kills(
        "processes_killed_at_random_lose_nothing_on_postgres",
        3,
        &env,
    );
    giong::block_on(async {
        let p = pool(&url);
        let row = p
            .query_one(
                &format!(
                    "SELECT (SELECT count(*) FROM {WORKFLOWS} WHERE key LIKE '%/%'),
                            (SELECT count(*) FROM {WORKFLOWS} WHERE finished IS NULL),
                            (SELECT count(*) FROM inside),
                            (SELECT count(DISTINCT (id, step)) FROM inside),
                            (SELECT count(*) FROM plain WHERE key NOT LIKE 'at once %'),
                            (SELECT sum(runs)::bigint FROM plain
                             WHERE key NOT LIKE 'at once %'),
                            (SELECT count(*) FROM plain WHERE key LIKE 'at once %')"
                ),
                &[],
            )
            .await
            .unwrap();
        let n = |i: usize| row.get::<i64>(i).unwrap() as u64;
        eprintln!("{kills} kills, {} plain steps run again", n(5) - n(4));
        assert_eq!(n(0), workflows() + at_once());
        assert_eq!(n(1), 0, "unfinished");
        assert_eq!(n(2), 2 * workflows(), "writes of transactional steps");
        assert_eq!(n(3), 2 * workflows(), "distinct ones");
        assert_eq!(n(4), workflows(), "effects of plain steps, by their key");
        assert_eq!(n(6), at_once(), "outputs of workflows without steps");
        assert!(kills > 0);
    });
}
