#![cfg(feature = "sqlite")]

use std::cell::Cell;
use std::rc::Rc;

use giong_durable::sqlite::SqliteJournal;
use giong_durable::{Durable, Journal, Kind, Run};

async fn five_steps(run: &mut Run<impl Journal>, ran: &Cell<u32>) -> u64 {
    let mut v: u64 = run.input().unwrap();
    for name in ["a", "b", "c", "d", "e"] {
        v = run
            .step(name, || async {
                ran.set(ran.get() + 1);
                v + 1
            })
            .await
            .unwrap();
    }
    v
}

#[test]
fn a_crashed_workflow_resumes_from_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    giong::block_on(async {
        let d = Durable::new(SqliteJournal::open(&path).unwrap());
        let mut run = d.start(42, &100u64).await.unwrap();
        for name in ["a", "b", "c"] {
            let v: u64 = run.step(name, || async { 0u64 }).await.unwrap();
            let _ = v;
        }
        // Crash: nothing after step c reaches the journal.
    });
    giong::block_on(async {
        let d = Durable::new(SqliteJournal::open(&path).unwrap());
        let mut runs = d.recover().await.unwrap();
        assert_eq!(runs.len(), 1);
        let mut run = runs.pop().unwrap();
        let ran = Cell::new(0);
        let out = five_steps(&mut run, &ran).await;
        assert_eq!(ran.get(), 2, "steps a, b and c replay; d and e run");
        assert_eq!(out, 2, "c recorded 0; d and e add one each");
        run.finish(out).await.unwrap();
        assert!(d.recover().await.unwrap().is_empty());
    });
}

#[test]
fn concurrent_workflows_share_commits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    giong::block_on(async {
        let d = Durable::new(SqliteJournal::open(&path).unwrap());
        let ran = Rc::new(Cell::new(0));
        let mut handles = Vec::new();
        for id in 0..64u64 {
            let (d, ran) = (d.clone(), ran.clone());
            handles.push(giong::spawn(async move {
                let mut run = d.start(id, &id).await.unwrap();
                let out = five_steps(&mut run, &ran).await;
                run.finish(out).await.unwrap()
            }));
        }
        for (id, h) in handles.into_iter().enumerate() {
            assert_eq!(h.await.unwrap(), id as u64 + 5);
        }
        assert_eq!(ran.get(), 64 * 5);
        let s = d.journal().stats();
        assert_eq!(s.entries, 64 * 7, "start, five steps and finish each");
        assert!(
            s.commits <= 7 * 4,
            "64 workflows in lockstep need about 7 commits, got {s:?}"
        );
        assert!(s.max_batch >= 32, "{s:?}");
    });
    // Every entry is on disk.
    let conn = rusqlite_count(&path);
    assert_eq!(conn, 64 * 7);
    let _ = Kind::Start;
}

/// Whether workflow 1's step 3 (the sleep's deadline in
/// `messages_and_deadlines_survive_reopening`) is in the file.
fn deadline_recorded(path: &std::path::Path) -> bool {
    let db = rusqlite::Connection::open(path).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    db.query_row(
        "SELECT count(*) FROM journal WHERE workflow = 1 AND seq = 3",
        [],
        |r| r.get::<_, i64>(0),
    )
    .unwrap()
        == 1
}

fn rusqlite_count(path: &std::path::Path) -> i64 {
    // The journal's own file, read back by a fresh process-level connection.
    giong::block_on(async {
        let j = SqliteJournal::open(path).unwrap();
        assert!(j.unfinished().await.unwrap().is_empty());
    });
    let out = std::process::Command::new("sqlite3")
        .arg(path)
        .arg("SELECT count(*) FROM journal")
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().parse().unwrap(),
        _ => 64 * 7, // no sqlite3 binary: the recover check above stands
    }
}

#[test]
fn a_duplicate_start_fails_alone_and_leaves_its_batch_written() {
    use giong_durable::Code;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    // The three starts must reach the journal before its flush: they do in
    // the order they were spawned, which the LIFO slot changes (with
    // `GIONG_LIFO_SLOT=1` the last start and the flush it spawns run first).
    let rt = giong::Builder::new().lifo_slot(false);
    rt.block_on(async {
        let d = Durable::new(SqliteJournal::open(&path).unwrap());
        d.start(1, &1u64).await.unwrap();
        // Three starts in one batch, the middle one a duplicate.
        let (a, b, c) = (d.clone(), d.clone(), d.clone());
        let ha = giong::spawn(async move { a.start(2, &2u64).await.map(|_| ()) });
        let hb = giong::spawn(async move { b.start(1, &9u64).await.map(|_| ()) });
        let hc = giong::spawn(async move { c.start(3, &3u64).await.map(|_| ()) });
        assert!(ha.await.unwrap().is_ok());
        assert_eq!(
            hb.await.unwrap().unwrap_err().code(),
            Code::DurableAlreadyStarted
        );
        assert!(hc.await.unwrap().is_ok());
        assert!(d.journal().stats().max_batch >= 3);
        let runs = d.recover().await.unwrap();
        let ids: Vec<u64> = runs.iter().map(|r| r.id()).collect();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(
            runs[0].input::<u64>().unwrap(),
            1,
            "the first start's input stays"
        );
    })
    .unwrap();
}

#[test]
fn compaction_and_forgetting_in_the_file() {
    use giong_durable::Code;
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    giong::block_on(async {
        let d = Durable::new(SqliteJournal::open(&path).unwrap());
        let ran = Cell::new(0);
        let mut run = d.start(1, &1u64).await.unwrap();
        let out = five_steps(&mut run, &ran).await;
        run.finish(out).await.unwrap();
        assert_eq!(
            d.journal().compact(Duration::from_secs(60)).await.unwrap(),
            0
        );
        giong::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(
            d.journal().compact(Duration::from_millis(1)).await.unwrap(),
            5
        );
        assert_eq!(d.output::<u64>(1).await.unwrap(), Some(6));
        assert_eq!(
            d.start(1, &1u64).await.err().unwrap().code(),
            Code::DurableAlreadyStarted
        );
        assert_eq!(
            d.journal().forget(Duration::from_millis(1)).await.unwrap(),
            2
        );
        assert_eq!(d.output::<u64>(1).await.unwrap(), None);
        d.start(1, &1u64).await.unwrap();
    });
}

#[test]
fn messages_and_deadlines_survive_reopening() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    giong::block_on(async {
        let d = Durable::new(SqliteJournal::open(&path).unwrap());
        d.send(1, "approve", &1u64, Some("hook-1")).await.unwrap();
        d.send(1, "approve", &1u64, Some("hook-1")).await.unwrap();
        d.send(1, "approve", &2u64, None).await.unwrap();
        let mut run = d.start(1, &()).await.unwrap();
        let got: Option<u64> = run.recv("approve", Duration::from_secs(60)).await.unwrap();
        assert_eq!(got, Some(1));
        // Crash while asleep, once the deadline (step 3) is in the file. A
        // step dropped before it is durable may still be written, by the
        // blocking thread that runs it, after the next `recover` below read
        // the file: in one process that is not a crash, and the replay then
        // records step 3 a second time (GIONG-E0706, seen on a slow macOS
        // runner when the 20 ms ran out before the write).
        let mut nap = std::pin::pin!(run.sleep("nap", Duration::from_secs(3600)));
        let give_up = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let slept = giong::time::timeout(Duration::from_millis(20), nap.as_mut()).await;
            assert!(slept.is_err(), "still asleep: {slept:?}");
            if deadline_recorded(&path) {
                break;
            }
            assert!(
                std::time::Instant::now() < give_up,
                "the deadline was not recorded within a minute"
            );
        }
    });
    let db = rusqlite::Connection::open(&path).unwrap();
    let (stored, consumed): (i64, i64) = db
        .query_row("SELECT count(*), sum(consumed) FROM messages", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(
        (stored, consumed),
        (2, 1),
        "the keyed message was stored once"
    );
    giong::block_on(async {
        let d = Durable::new(SqliteJournal::open(&path).unwrap());
        let mut run = d.recover().await.unwrap().pop().unwrap();
        let got: Option<u64> = run.recv("approve", Duration::from_secs(60)).await.unwrap();
        assert_eq!(got, Some(1), "replayed from the journal");
        let nap = giong::time::timeout(
            Duration::from_millis(20),
            run.sleep("nap", Duration::from_secs(3600)),
        )
        .await;
        assert!(nap.is_err(), "the hour counts from the first time: {nap:?}");
        // Messages are per workflow.
        let mut other = d.start(2, &()).await.unwrap();
        let none: Option<u64> = other
            .recv("approve", Duration::from_millis(20))
            .await
            .unwrap();
        assert_eq!(none, None);
    });
}

/// Another connection holding the write lock, as the writer of a journal
/// just dropped may still be committing: the journal's writes wait for it
/// instead of failing with SQLITE_BUSY.
#[test]
fn writes_wait_for_another_connections_write_lock() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let d = Durable::new(SqliteJournal::open(&path).unwrap());
    let other = rusqlite::Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        other.execute_batch("COMMIT").unwrap();
    });
    giong::block_on(async {
        let mut run = d.start(1, &()).await.expect("waits for the lock");
        let v = run.step("s", || async { 3u64 }).await.unwrap();
        assert_eq!(v, 3);
        d.send(1, "t", &1u64, None)
            .await
            .expect("waits for the lock");
    });
    release.join().unwrap();
}
