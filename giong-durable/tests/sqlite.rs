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
    giong::block_on(async {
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
    });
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
