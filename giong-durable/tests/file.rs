//! The file journal: the same behaviour as the SQLite journal's tests, plus
//! what only a log file has to get right: a torn last batch cut off on open,
//! damaged bytes, rewriting, and one writer per file.

use std::cell::Cell;
use std::rc::Rc;

use giong_durable::file::FileJournal;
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
    let path = dir.path().join("journal.log");
    giong::block_on(async {
        let d = Durable::new(FileJournal::open(&path).unwrap());
        let mut run = d.start(42, &100u64).await.unwrap();
        for name in ["a", "b", "c"] {
            let v: u64 = run.step(name, || async { 0u64 }).await.unwrap();
            let _ = v;
        }
        // Crash: nothing after step c reaches the journal.
    });
    giong::block_on(async {
        let d = Durable::new(FileJournal::open(&path).unwrap());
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
    let path = dir.path().join("journal.log");
    giong::block_on(async {
        let d = Durable::new(FileJournal::open(&path).unwrap());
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
    giong::block_on(async {
        let j = FileJournal::open(&path).unwrap();
        assert!(j.unfinished().await.unwrap().is_empty());
        for id in 0..64u64 {
            let out = j.output(id).await.unwrap().expect("finished");
            assert_eq!(<u64 as giong_durable::Value>::decode(&out).unwrap(), id + 5);
        }
    });
    let _ = Kind::Start;
}

#[test]
fn a_duplicate_start_fails_alone_and_leaves_its_batch_written() {
    use giong_durable::Code;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.log");
    // The three starts must reach the journal before its flush: they do in
    // the order they were spawned, which the LIFO slot changes (with
    // `GIONG_LIFO_SLOT=1` the last start and the flush it spawns run first).
    let rt = giong::Builder::new().lifo_slot(false);
    rt.block_on(async {
        let d = Durable::new(FileJournal::open(&path).unwrap());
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
    let path = dir.path().join("journal.log");
    giong::block_on(async {
        let d = Durable::new(FileJournal::open(&path).unwrap());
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
    let path = dir.path().join("journal.log");
    giong::block_on(async {
        let d = Durable::new(FileJournal::open(&path).unwrap());
        d.send(1, "approve", &1u64, Some("hook-1")).await.unwrap();
        d.send(1, "approve", &1u64, Some("hook-1")).await.unwrap();
        d.send(1, "approve", &2u64, None).await.unwrap();
        let mut run = d.start(1, &()).await.unwrap();
        let got: Option<u64> = run.recv("approve", Duration::from_secs(60)).await.unwrap();
        assert_eq!(got, Some(1));
        // Crash while asleep.
        let nap = giong::time::timeout(
            Duration::from_millis(20),
            run.sleep("nap", Duration::from_secs(3600)),
        )
        .await;
        assert!(nap.is_err(), "still asleep: {nap:?}");
    });
    giong::block_on(async {
        let d = Durable::new(FileJournal::open(&path).unwrap());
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

/// Writes workflows one commit at a time, keeping the file's size after
/// each commit; returns the sizes.
fn write_in_commits(path: &std::path::Path) -> Vec<u64> {
    giong::block_on(async {
        let d = Durable::new(FileJournal::open(path).unwrap());
        let mut sizes = vec![d.journal().size().0];
        for id in 0..6u64 {
            let mut run = d.start(id, &id).await.unwrap();
            sizes.push(d.journal().size().0);
            for name in ["a", "b"] {
                run.step(name, || async { id * 10 }).await.unwrap();
                sizes.push(d.journal().size().0);
            }
            d.send(id, "t", &id, Some(&format!("k{id}"))).await.unwrap();
            sizes.push(d.journal().size().0);
            if id % 2 == 0 {
                run.finish(id).await.unwrap();
                sizes.push(d.journal().size().0);
            }
        }
        sizes
    })
}

/// What a journal holds, as comparable text: unfinished workflows with their
/// entries, outputs, and messages.
fn contents(path: &std::path::Path) -> String {
    giong::block_on(async {
        let j = FileJournal::open(path).unwrap();
        let mut out = String::new();
        for w in j.unfinished().await.unwrap() {
            for e in w {
                out += &format!("{}:{}:{:?}:{:?} ", e.workflow, e.seq, e.kind, e.data);
            }
            out += "| ";
        }
        for id in 0..6u64 {
            out += &format!("out{id}={:?} ", j.output(id).await.unwrap());
            out += &format!("msg{id}={:?} ", j.receive(id, "t", &[]).await.unwrap());
        }
        out
    })
}

/// A crash can leave the last batch cut anywhere: every cut reopens to the
/// state of the last whole commit before it, and the cut bytes are dropped
/// from the file so later appends follow valid records.
#[test]
fn a_torn_tail_is_cut_back_to_the_last_whole_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.log");
    let sizes = write_in_commits(&path);
    let full = std::fs::read(&path).unwrap();
    // Past the log the file holds the zeros it was grown with.
    let last = *sizes.last().unwrap() as usize;
    assert!(full[last..].iter().all(|&b| b == 0) && full.len() > last);
    let full = full[..last].to_vec();
    // The state after each commit.
    let states: Vec<String> = sizes
        .iter()
        .map(|&n| {
            let p = dir.path().join(format!("at-{n}.log"));
            std::fs::write(&p, &full[..n as usize]).unwrap();
            let state = contents(&p);
            std::fs::remove_file(&p).unwrap();
            let _ = std::fs::remove_file(dir.path().join(format!("at-{n}.log.lock")));
            state
        })
        .collect();
    let cut = dir.path().join("cut.log");
    for len in sizes[0] as usize..full.len() {
        std::fs::write(&cut, &full[..len]).unwrap();
        // The last commit that ends at or before the cut.
        let i = sizes.iter().rposition(|&n| n as usize <= len).unwrap();
        let j = FileJournal::open(&cut).unwrap();
        let torn = &full[sizes[i] as usize..len];
        let want = torn.iter().rposition(|&b| b != 0).map_or(0, |n| n + 1);
        assert_eq!(j.cut_on_open(), want as u64, "cut at {len}");
        drop(j);
        assert_eq!(contents(&cut), states[i], "cut at {len}");
        // The same with the zeros the file was grown with after it. Where
        // the torn record's missing bytes were zeros anyway (a start whose
        // input is 0), the zeros complete it, and it reads back whole: the
        // next commit, never anything else.
        let mut padded = full[..len].to_vec();
        padded.resize(len + 4096, 0);
        std::fs::write(&cut, &padded).unwrap();
        let got = contents(&cut);
        assert!(
            got == states[i] || states.get(i + 1) == Some(&got),
            "cut at {len}, padded: {got}"
        );
    }
}

/// A damaged byte in the last batch (a sector half written) fails its CRC:
/// that batch is dropped, never misread.
#[test]
fn a_damaged_last_batch_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.log");
    let sizes = write_in_commits(&path);
    let full = std::fs::read(&path).unwrap();
    let full = full[..*sizes.last().unwrap() as usize].to_vec();
    let before = sizes[sizes.len() - 2] as usize;
    let want = {
        let p = dir.path().join("before.log");
        std::fs::write(&p, &full[..before]).unwrap();
        contents(&p)
    };
    let bad = dir.path().join("bad.log");
    for at in before..full.len() {
        for flip in [0x01u8, 0x80] {
            let mut bytes = full.clone();
            bytes[at] ^= flip;
            std::fs::write(&bad, &bytes).unwrap();
            assert_eq!(contents(&bad), want, "byte {at} ^ {flip:#x}");
        }
    }
}

#[test]
fn appends_after_a_cut_follow_the_valid_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.log");
    let sizes = write_in_commits(&path);
    let full = std::fs::read(&path).unwrap();
    std::fs::write(&path, &full[..*sizes.last().unwrap() as usize - 3]).unwrap();
    giong::block_on(async {
        let d = Durable::new(FileJournal::open(&path).unwrap());
        assert!(d.journal().cut_on_open() > 0);
        let mut run = d.start(100, &7u64).await.unwrap();
        run.step("x", || async { 1u64 }).await.unwrap();
    });
    giong::block_on(async {
        let d = Durable::new(FileJournal::open(&path).unwrap());
        assert_eq!(d.journal().cut_on_open(), 0);
        let ids: Vec<u64> = d.recover().await.unwrap().iter().map(|r| r.id()).collect();
        assert!(ids.contains(&100), "{ids:?}");
    });
}

/// Damage in a batch that later batches follow was acknowledged: the
/// journal refuses to open rather than cut it, and leaves the file as it
/// is. Every byte of every batch but the last is tried.
#[test]
fn damage_before_the_last_batch_refuses_to_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.log");
    let sizes = write_in_commits(&path);
    // The log only, as in the tests above: past it the file holds the
    // 4 MiB of zeros it was grown with, which every one of the thousands
    // of tries below would copy, write, read and scan again (16 minutes
    // under ThreadSanitizer on CI, a third of the job, for bytes that are
    // not what this test damages).
    let file = std::fs::read(&path).unwrap();
    let file = file[..*sizes.last().unwrap() as usize].to_vec();
    let last_batch = sizes[sizes.len() - 2] as usize;
    let bad = dir.path().join("bad.log");
    for at in sizes[0] as usize..last_batch {
        let mut bytes = file.clone();
        bytes[at] ^= 0x10;
        std::fs::write(&bad, &bytes).unwrap();
        let Some(err) = FileJournal::open(&bad).err() else {
            panic!("byte {at} of {last_batch} ({sizes:?}): opened");
        };
        assert_eq!(err.code(), giong::error::Code::DurableJournal);
        assert!(
            err.message().contains("damaged"),
            "byte {at}: {}",
            err.message()
        );
        assert_eq!(
            std::fs::read(&bad).unwrap(),
            bytes,
            "byte {at}: file changed"
        );
    }
}

/// The case from the review: three batches, a bit flipped in the first.
#[test]
fn a_flipped_bit_in_the_first_of_three_batches_refuses_to_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.log");
    let first = giong::block_on(async {
        let d = Durable::new(FileJournal::open(&path).unwrap());
        let mut ends = Vec::new();
        for id in 0..3u64 {
            d.start(id, &id).await.unwrap();
            ends.push(d.journal().size().0);
        }
        ends[0]
    });
    let mut bytes = std::fs::read(&path).unwrap();
    // A byte of the first record's body.
    bytes[8 + 8 + 3] ^= 0x01;
    assert!(8 + 8 + 3 < first as usize);
    std::fs::write(&path, &bytes).unwrap();
    let err = FileJournal::open(&path).err().expect("refused");
    assert!(
        err.message().contains("damaged at byte 8"),
        "{}",
        err.message()
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

/// The rewrite's temporary file is `<path>.new`: journals `j.0` and `j.1`
/// do not share one, and a file named `j.new` is not touched.
#[test]
fn the_rewrite_writes_next_to_its_own_log() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("j.new");
    std::fs::write(&other, b"keep").unwrap();
    let path = dir.path().join("j.0");
    let big = vec![1u8; 64 * 1024];
    giong::block_on(async {
        let d = Durable::new(FileJournal::open(&path).unwrap());
        for id in 0..20u64 {
            let mut run = d.start(id, &id).await.unwrap();
            let _: Vec<u8> = run.step("big", || async { big.clone() }).await.unwrap();
            run.finish(id).await.unwrap();
        }
        giong::time::sleep(Duration::from_millis(5)).await;
        d.journal().compact(Duration::from_millis(1)).await.unwrap();
        let (size, _) = d.journal().size();
        assert!(size < 64 * 1024, "rewritten: {size}");
    });
    assert_eq!(std::fs::read(&other).unwrap(), b"keep");
    assert!(!dir.path().join("j.0.new").exists());
    assert_eq!(FileJournal::open(&path).unwrap().cut_on_open(), 0);
}

#[test]
fn a_file_that_is_not_a_journal_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.log");
    std::fs::write(&path, b"SQLite format 3\0").unwrap();
    let err = FileJournal::open(&path).err().unwrap();
    assert!(err.message().contains("GIONGJL1"), "{}", err.message());
}

#[cfg(unix)]
#[test]
fn one_journal_per_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.log");
    let first = FileJournal::open(&path).unwrap();
    let err = FileJournal::open(&path).err().unwrap();
    assert!(
        err.message().contains("open in another journal"),
        "{}",
        err.message()
    );
    drop(first);
    FileJournal::open(&path).unwrap();
}

/// Compaction appends delete records; once most of the file is dead it is
/// rewritten with the live records only, and everything still reads back,
/// before and after reopening.
#[test]
fn the_log_is_rewritten_when_mostly_dead() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.log");
    let big = vec![7u8; 64 * 1024];
    giong::block_on(async {
        let d = Durable::new(FileJournal::open(&path).unwrap());
        for id in 0..40u64 {
            let mut run = d.start(id, &id).await.unwrap();
            let v: Vec<u8> = run.step("big", || async { big.clone() }).await.unwrap();
            assert_eq!(v.len(), big.len());
            d.send(id, "t", &id, Some(&format!("k{id}"))).await.unwrap();
            if id < 36 {
                run.finish(id).await.unwrap();
            }
        }
        let (size, live) = d.journal().size();
        // Dead so far: only the batches' commit records.
        assert!(
            size > 40 * 64 * 1024 && size > live && size - live < 4096,
            "{size} {live}"
        );
        giong::time::sleep(Duration::from_millis(5)).await;
        // 36 big steps and 36 messages.
        assert_eq!(
            d.journal().compact(Duration::from_millis(1)).await.unwrap(),
            72
        );
        let (size, live) = d.journal().size();
        assert!(size < 5 * 64 * 1024, "rewritten: {size} {live}");
        assert_eq!(size, live);
        for id in 0..36u64 {
            assert_eq!(d.output::<u64>(id).await.unwrap(), Some(id));
        }
        // A keyed message of a compacted workflow can be sent again.
        d.send(0, "t", &0u64, Some("k0")).await.unwrap();
        assert_eq!(
            d.journal().receive(0, "t", &[]).await.unwrap().map(|m| m.0),
            Some(41)
        );
        assert_eq!(d.recover().await.unwrap().len(), 4);
    });
    giong::block_on(async {
        let d = Durable::new(FileJournal::open(&path).unwrap());
        assert_eq!(d.journal().cut_on_open(), 0);
        let runs = d.recover().await.unwrap();
        assert_eq!(runs.len(), 4);
        for mut run in runs {
            let v: Vec<u8> = run
                .step("big", || async { unreachable!("replayed") })
                .await
                .unwrap();
            assert_eq!(v, big);
        }
        for id in 0..36u64 {
            assert_eq!(d.output::<u64>(id).await.unwrap(), Some(id));
        }
        assert_eq!(
            d.journal()
                .receive(36, "t", &[])
                .await
                .unwrap()
                .map(|m| m.0),
            Some(37)
        );
        // Message ids keep growing across the rewrite.
        d.send(99, "t", &0u64, None).await.unwrap();
        assert_eq!(
            d.journal()
                .receive(99, "t", &[])
                .await
                .unwrap()
                .map(|m| m.0),
            Some(42)
        );
    });
}
