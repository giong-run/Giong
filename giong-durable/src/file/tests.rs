//! Tests that need to see inside the file journal: its key, its limits made
//! small, and the calls it makes. What the public API shows is tested in
//! `tests/file.rs`.

mod power_loss;

use super::disk::{Call, Event};
use super::format::{
    entry_name, Header, CHECK, COMMIT, COMMIT_SIZE, HEADER, LEN, MAGIC, MAX_RECORD,
};
use super::hash::Key as FileKey;
use super::log::Limits;
use super::*;
use crate::{Code, Durable, Failure, Run};

/// Small sizes, so that short tests go through every edge: records longer
/// than a chunk, growth, and rewrites.
const SMALL: Limits = Limits {
    chunk: 100,
    grow: 4096,
    rewrite_after: 2000,
};

/// Never written anew.
const NO_REWRITE: Limits = Limits {
    rewrite_after: u64::MAX,
    ..SMALL
};

/// The start of the workflow `w/<id>`, whose run begins with the time 1.
fn start(id: u64, input: &[u8]) -> Start {
    Start {
        key: format!("w/{id}").into(),
        run: 1 << 80 | u128::from(id),
        input: input.into(),
    }
}

fn step(seq: u32, data: &[u8]) -> Record {
    Record {
        seq,
        kind: Kind::Step,
        name: format!("s{seq}").into(),
        data: data.to_vec(),
        takes: None,
    }
}

/// `record`, which received the message `id`.
fn taking(id: u64, record: Record) -> Record {
    Record {
        takes: Some(id),
        ..record
    }
}

fn finish(seq: u32, data: &[u8]) -> Record {
    Record {
        kind: Kind::Finish,
        ..step(seq, data)
    }
}

fn message(id: u64, topic: &str, key: Option<&str>, data: &[u8]) -> Message {
    Message {
        to: start(id, b"").key,
        topic: topic.into(),
        key: key.map(Into::into),
        data: data.to_vec(),
        from: None,
    }
}

/// Every unfinished workflow in `j`: its key, input and records.
async fn unfinished(j: &FileJournal) -> Result<Vec<(Key, Vec<u8>, Vec<Record>)>, Error> {
    let (_, runs) =
        j.gc.backend()
            .look(|index| index.workflows.keys().copied().collect::<Vec<_>>());
    let mut all = Vec::new();
    for run in runs {
        if let Some(w) = j.unfinished(run, &mut j.pace()).await? {
            assert_eq!(w.start.run, run);
            all.push((w.start.key, w.start.input.to_vec(), w.records));
        }
    }
    Ok(all)
}

/// [`unfinished`]'s answer for one workflow.
fn one(id: u64, input: &[u8], records: &[Record]) -> (Key, Vec<u8>, Vec<Record>) {
    (start(id, b"").key, input.to_vec(), records.to_vec())
}

/// A runtime that ends in the middle of a commit or a rewrite leaves files
/// that are not what the journal has in mind. What it acknowledges after
/// that is found if the process dies right then, and so is what it
/// acknowledged before.
#[test]
fn what_a_runtime_left_halfway_is_not_built_on() {
    let dir = tempfile::tempdir().unwrap();
    for call in [Call::Write, Call::Sync, Call::Rename, Call::SyncDir] {
        let path = dir.path().join(format!("{call:?}"));
        let j = Rc::new(FileJournal::open_with(&path, SMALL).unwrap());
        let batch = async |ops: Vec<Op>| {
            for op in ops {
                let j = j.clone();
                giong::spawn(async move { j.gc.append(op).await });
            }
            let hangs = async {
                while j.gc.backend().disk.hang.get().is_some() {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
            };
            let hangs = giong::time::timeout(Duration::from_secs(20), hangs).await;
            hangs.unwrap_or_else(|_| panic!("no {call:?}"));
        };
        giong::block_on(async {
            j.start(start(9, b"early")).await.unwrap();
            assert!(j.send(message(9, "t", None, b"m")).await.unwrap());
            let id = j.receive(&start(9, b"").key, "t").await.unwrap();
            let got = taking(id.unwrap().0, step(1, b""));
            // Enough for a rewrite, once the workflow finished.
            j.start(start(8, b"")).await.unwrap();
            j.append(&start(8, b""), step(1, &[8; 3000])).await.unwrap();
            j.gc.idle().await;
            j.gc.backend().disk.hang.set(Some(call));
            // Of the size of the batch below and a record more: a commit
            // record is as long as the one in the middle.
            let mut ops = vec![
                Op::Start(start(1, b"abc")),
                Op::Entry(start(9, b"").key, start(9, b"").run, got),
                Op::Start(start(2, b"abc")),
            ];
            if matches!(call, Call::Rename | Call::SyncDir) {
                let eight = start(8, b"");
                ops.push(Op::Entry(eight.key, eight.run, finish(2, b"")));
            }
            batch(ops).await;
        });
        let found = |what: &str| {
            let to = dir.path().join("copy");
            std::fs::copy(&path, &to).unwrap();
            let copy = FileJournal::open_with(&to, SMALL)
                .unwrap_or_else(|e| panic!("{call:?}, {what}: {e}"));
            // As long, and as much of it dead, as the one in use has it.
            assert_eq!(copy.size(), j.size(), "{call:?}, {what}");
            let allocated = j.gc.backend().allocated.get();
            assert_eq!(path.metadata().unwrap().len(), allocated, "{call:?}");
            giong::block_on(unfinished(&copy)).unwrap()
        };
        giong::block_on(async {
            match j.start(start(1, b"abc")).await {
                Ok(()) => {}
                // It was written after all.
                Err(e) => assert_eq!(e.code(), Code::DurableAlreadyStarted, "{e}"),
            }
        });
        let after = found("a start");
        assert!(after.contains(&one(1, b"abc", &[])), "{call:?}: {after:?}");
        giong::block_on(async { j.append(&start(1, b"abc"), step(1, b"x")).await }).unwrap();
        let after = found("a step");
        let w = one(1, b"abc", &[step(1, b"x")]);
        assert!(after.contains(&w), "{call:?}: {after:?}");
        // With its step, if that was written after all.
        let early = one(9, b"early", &[]);
        let early = after.iter().any(|w| (&w.0, &w.1) == (&early.0, &early.1));
        assert!(early, "{call:?}: {after:?}");
    }
}

/// Waits until the clock has moved on, so that what finished before is older
/// than `Duration::ZERO`.
async fn a_later_millisecond() {
    let start = now_ms();
    while now_ms() <= start {
        giong::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Changes one bit of the file at `path`.
fn flip(path: &Path, at: u64) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes[at as usize] ^= 0x10;
    std::fs::write(path, bytes).unwrap();
}

fn key(j: &FileJournal) -> FileKey {
    j.gc.backend().look(|_| ()).0.key
}

/// The record of `kind` with `body`, as a file with `key` has it.
fn record(key: FileKey, kind: u8, body: &[u8]) -> Vec<u8> {
    let mut b = ((1 + body.len()) as u32).to_le_bytes().to_vec();
    b.push(kind);
    b.extend_from_slice(body);
    let check = key.hash(&b);
    b.extend_from_slice(&check.to_le_bytes());
    b
}

/// The vectors of an implementation checked against the ones published for
/// SipHash-2-4: messages 00, 01, 02... under the key 00..0f.
#[test]
fn the_check_is_siphash_1_3() {
    let key = FileKey::from_bytes(std::array::from_fn(|i| i as u8));
    let message: Vec<u8> = (0..63).collect();
    for (len, want) in [
        (0, 0xabac_0158_050f_c4dc),
        (1, 0xc9f4_9bf3_7d57_ca93),
        (7, 0xd392_7d98_9bb1_1140),
        (8, 0x3690_9511_8d29_9a8e),
        (9, 0x25a4_8eb3_6c06_3de4),
        (15, 0xd320_d86d_2a51_9956),
        (16, 0xcc4f_dd1a_7d90_8b66),
        (63, 0x9d19_9062_b7bb_b3a8),
    ] {
        let message = &message[..len];
        assert_eq!(key.hash(message), want, "{len} bytes");
        // In two and three pieces, cut anywhere.
        for a in 0..=len {
            for b in a..=len {
                let mut h = key.hasher();
                h.write(&message[..a]);
                h.write(&message[a..b]);
                h.write(&message[b..]);
                assert_eq!(h.finish(), want, "{len} bytes cut at {a} and {b}");
            }
        }
    }
}

/// What the index says lies somewhere is looked at once more: another entry
/// there is not passed on.
#[test]
fn an_entry_is_read_as_the_one_it_is() {
    let head = |run: u128, seq: u32| {
        let (run, seq, name) = (run.to_le_bytes(), seq.to_le_bytes(), 3u32.to_le_bytes());
        [&[0; LEN + 1][..], &run, &seq, &[0], &name].concat()
    };
    let read = |run, seq| entry_name(&head(run, seq), b"ask it", 7, 2).map(str::to_owned);
    assert_eq!(read(7, 2).as_deref(), Some("ask"));
    assert_eq!((read(8, 2), read(7, 3)), (None, None));
}

#[test]
fn every_file_has_a_key_of_its_own() {
    let mut halves = std::collections::HashSet::new();
    for _ in 0..100 {
        let key = FileKey::random().to_bytes();
        halves.extend([key[..8].to_vec(), key[8..].to_vec()]);
    }
    assert_eq!(halves.len(), 200);
}

/// A value and a message's topic and key, whatever they are, fit a record.
const _: () = assert!(crate::value::MAX_VALUE + 4096 < MAX_RECORD);

/// A crash while the file is made leaves it short, or as long as its header
/// and full of zeros: nothing was ever recorded in it, so it opens as a new
/// one. Anything else that is not a journal is refused and left alone.
#[test]
fn a_file_whose_creation_was_interrupted_opens_as_new() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let header = Header {
        key: FileKey::random(),
        whole: HEADER as u64,
    }
    .encode();
    let mut fresh: Vec<Vec<u8>> = (0..=HEADER).map(|n| vec![0; n]).collect();
    fresh.extend((0..HEADER).map(|n| header[..n].to_vec()));
    for bytes in fresh {
        std::fs::write(&path, &bytes).unwrap();
        giong::block_on(async {
            let j =
                FileJournal::open_with(&path, SMALL).unwrap_or_else(|e| panic!("{bytes:?}: {e}"));
            assert_eq!((j.size(), j.cut_on_open()), ((40, 40), 0));
            j.start(start(1, b"x")).await.unwrap();
        });
        giong::block_on(async {
            let j = FileJournal::open_with(&path, SMALL).unwrap();
            assert_eq!(unfinished(&j).await.unwrap(), [one(1, b"x", &[])]);
        });
    }
    let mut damaged = header.to_vec();
    damaged[20] ^= 1;
    for (bytes, why) in [
        (vec![0; HEADER + 1], "does not start with GIONGJL2"),
        (b"hello".to_vec(), "does not start with GIONGJL2"),
        (vec![0, 0, 0, 1], "does not start with GIONGJL2"),
        (b"GIONGJL1".to_vec(), "does not start with GIONGJL2"),
        (vec![b' '; 100], "does not start with GIONGJL2"),
        (damaged, "header fails its check"),
    ] {
        std::fs::write(&path, &bytes).unwrap();
        let e = FileJournal::open_with(&path, SMALL).expect_err("refused");
        assert_eq!(e.code(), Code::DurableJournal);
        assert!(e.message().contains(why), "{bytes:?}: {e}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "left as it was");
    }
    assert_eq!(MAGIC, &header[..8]);
}

/// Records of every size around a chunk, with keys and topics longer than
/// one, read back the same: at once, after opening again, and after a
/// rewrite.
#[test]
fn records_longer_than_a_chunk_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let bytes = |id: u64, n: usize| -> Vec<u8> { (0..n).map(|i| (i as u64 + id) as u8).collect() };
    let sizes = || (0..120usize).chain([199, 200, 201, 1000, 5000]);
    let start = |id: u64, n: usize| Start {
        key: format!("w/{id}{}", "i".repeat(id as usize * 13 % 250)).into(),
        ..start(id, &bytes(id, n))
    };
    let topic = |id: u64| "t".repeat(id as usize * 7 % 250);
    let once = |id: u64| format!("{id}{}", "k".repeat(id as usize * 11 % 250));
    let to = |id: u64, topic: &str, n: usize| Message {
        to: start(id, 0).key,
        ..message(id, topic, Some(&once(id)), &bytes(id + 2, n))
    };
    let check = |j: FileJournal| async move {
        let all = unfinished(&j).await.unwrap();
        assert_eq!(all.len(), sizes().count());
        for ((key, input, records), (id, n)) in all.into_iter().zip((0u64..).zip(sizes())) {
            let s = start(id, n);
            assert!(key == s.key && input[..] == s.input[..], "{id}");
            assert_eq!(records, [step(1, &bytes(id + 1, n))]);
            assert_eq!(j.input(&key).await.unwrap().unwrap(), input);
            let got = j.receive(&key, &topic(id)).await.unwrap();
            // Every third was consumed.
            let want = (id % 3 != 0).then(|| bytes(id + 2, n));
            assert_eq!(got.map(|m| m.1), want);
            // The same key again is not stored.
            assert!(j.send(to(id, "again", 0)).await.unwrap());
            assert_eq!(j.receive(&key, "again").await.unwrap(), None);
        }
        j
    };
    giong::block_on(async {
        let j = FileJournal::open_with(&path, NO_REWRITE).unwrap();
        for (id, n) in (0u64..).zip(sizes()) {
            let s = start(id, n);
            j.start(s.clone()).await.unwrap();
            assert!(j.send(to(id, &topic(id), n)).await.unwrap());
            let mut r = step(1, &bytes(id + 1, n));
            if id % 3 == 0 {
                let got = j.receive(&s.key, &topic(id)).await.unwrap();
                r = taking(got.unwrap().0, r);
            }
            j.append(&s, r).await.unwrap();
        }
        // In pieces: others wait for no more than one, and nothing is held
        // in memory twice.
        for e in j.gc.backend().disk.trace.borrow().iter() {
            if let Event::Write(_, _, bytes) = e {
                assert!(bytes.len() < NO_REWRITE.chunk + 16, "{}", bytes.len());
            }
        }
        check(j).await;
    });
    giong::block_on(async {
        let j = check(FileJournal::open_with(&path, NO_REWRITE).unwrap()).await;
        let old = self::key(&j);
        j.gc.backend().rewrite().await.unwrap();
        assert_ne!(self::key(&j), old, "written anew");
        let (size, live) = j.size();
        assert_eq!(size, live);
        check(j).await;
    });
    giong::block_on(async {
        let j = FileJournal::open_with(&path, NO_REWRITE).unwrap();
        let (size, live) = j.size();
        assert_eq!(size, live, "the same count from the file");
        check(j).await;
    });
}

/// A value may hold bytes that look like the commit record of a later batch,
/// at every offset there is. After a crash that tore its batch they must not
/// pass for one: the journal would refuse to open for good.
#[test]
fn a_value_cannot_forge_a_later_batch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    // Opens a journal whose last batch, a value of commit records made with
    // `forged`, lost its first sector in a crash.
    let open = |forged: fn(FileKey) -> FileKey| {
        let _ = std::fs::remove_file(&path);
        let end = giong::block_on(async {
            let j = FileJournal::open_with(&path, SMALL).unwrap();
            let s = start(1, b"acknowledged");
            j.start(s.clone()).await.unwrap();
            let end = j.size().0;
            let commits = |start: u64| record(forged(key(&j)), COMMIT, &start.to_le_bytes());
            let value: Vec<u8> = (0..2000).flat_map(commits).collect();
            j.append(&s, step(1, &value)).await.unwrap();
            end as usize
        });
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[end..512].fill(0);
        std::fs::write(&path, bytes).unwrap();
        FileJournal::open_with(&path, SMALL)
    };
    // Whoever chose the value does not know the file's key, whatever other
    // key they have.
    for forged in [|_| FileKey::from_bytes([0; 16]), |_| FileKey::random()] {
        let j = open(forged).unwrap();
        assert!(j.cut_on_open() > 40_000);
        giong::block_on(async {
            let all = unfinished(&j).await.unwrap();
            assert_eq!(all, [one(1, b"acknowledged", &[])]);
        });
    }
    // The key is all that stands between: with it, the forgery works.
    let e = open(|key| key).expect_err("the scan finds commit records");
    assert!(e.message().contains("was acknowledged"), "{e}");
}

/// The last thing in a file may be a commit record whose check ends in zeros,
/// as the space after it does. It says all the same that the batch before it,
/// which is damaged, was acknowledged.
#[test]
fn a_later_batch_is_found_where_its_check_ends_in_zeros() {
    const FAR: usize = 20_000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let (end, key) = giong::block_on(async {
        let j = FileJournal::open_with(&path, SMALL).unwrap();
        j.start(start(1, b"acknowledged")).await.unwrap();
        (j.size().0 as usize, key(&j))
    });
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.truncate(end + FAR);
    bytes.resize(end + FAR, 0);
    let mut commits = (end + 1..end + FAR).map(|at| record(key, COMMIT, &at.to_le_bytes()));
    let commit = commits.find(|c| c.ends_with(&[0])).unwrap();
    // At every place in what is read at a time.
    for space in 0..SMALL.chunk {
        let after = vec![0; space % 3 * 1000];
        std::fs::write(
            &path,
            [&bytes[..end + FAR - space], &commit, &after].concat(),
        )
        .unwrap();
        let e = FileJournal::open_with(&path, SMALL).expect_err("damaged");
        assert!(e.message().contains("was acknowledged"), "{e}");
    }
}

/// A journal of finished workflows, just written anew.
async fn rewritten(path: &Path) -> FileJournal {
    let j = FileJournal::open_with(path, NO_REWRITE).unwrap();
    for id in 0..20 {
        let s = start(id, b"in");
        j.start(s.clone()).await.unwrap();
        j.append(&s, step(1, &[id as u8; 500])).await.unwrap();
        j.append(&s, finish(2, &[id as u8; 50])).await.unwrap();
    }
    let old = key(&j);
    j.gc.backend().rewrite().await.unwrap();
    assert_ne!(key(&j), old, "written anew");
    j
}

/// All that a rewrite wrote was durable before the file got its name:
/// damage anywhere in it is never the tear of a last batch, not even with no
/// batch after it.
#[test]
fn damage_in_a_log_just_rewritten_refuses_to_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let size = giong::block_on(async { rewritten(&path).await.size().0 });
    let whole = std::fs::read(&path).unwrap();
    assert_eq!(whole.len() as u64, size);
    for at in HEADER as u64..size {
        std::fs::write(&path, &whole).unwrap();
        flip(&path, at);
        let e = FileJournal::open_with(&path, SMALL).err();
        let e = e.unwrap_or_else(|| panic!("byte {at} of {size}: opened"));
        assert!(e.message().contains("was acknowledged"), "byte {at}: {e}");
    }
    // Shorter than it was when it got its name.
    std::fs::write(&path, &whole[..whole.len() - 3]).unwrap();
    assert!(FileJournal::open_with(&path, SMALL).is_err());
}

/// What the error for damage says to do works: a copy cut where the damaged
/// batch starts opens with what comes before, and is a journal like any
/// other from then on.
#[test]
fn a_copy_cut_before_the_damage_opens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let size = giong::block_on(async { rewritten(&path).await.size().0 });
    flip(&path, size / 2);
    let e = FileJournal::open_with(&path, SMALL).err().unwrap();
    let (_, at) = e.message().split_once("starts at byte ").unwrap();
    let digits = at.find(|c: char| !c.is_ascii_digit()).unwrap();
    let cut: usize = at[..digits].parse().unwrap();
    let copy = dir.path().join("copy");
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&copy, &bytes[..cut]).unwrap();
    let kept = giong::block_on(async {
        let j = FileJournal::open_with(&copy, NO_REWRITE).unwrap();
        let mut kept = 0;
        for id in 0..20 {
            if let Some(out) = j.outcome(&start(id, b"").key).await.unwrap() {
                assert_eq!(out, [id as u8; 50]);
                kept += 1;
            }
        }
        j.start(start(100, b"new")).await.unwrap();
        kept
    });
    assert!((1..20).contains(&kept), "{kept} kept");
    // A torn batch after that is a torn batch again, though the log is
    // still shorter than the rewrite made it.
    let end = {
        let j = FileJournal::open_with(&copy, SMALL).unwrap();
        assert!(j.size().0 < size);
        j.size().0
    };
    flip(&copy, end - 1);
    let j = FileJournal::open_with(&copy, SMALL).unwrap();
    assert!(j.cut_on_open() > 0);
    assert_eq!(j.size().0, cut as u64);
}

/// The first record of a new batch lands where a torn batch began. If it has
/// the size of the one that was there and the power goes, what follows must
/// not be the rest of the torn batch with its commit record.
#[test]
fn a_new_batch_cannot_continue_a_torn_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let (end, key) = giong::block_on(async {
        let j = FileJournal::open_with(&path, SMALL).unwrap();
        j.start(start(1, b"kept")).await.unwrap();
        (j.size().0, key(&j))
    });
    let started = |id: u64| {
        let s = start(id, b"");
        record(
            key,
            format::START,
            &format::encode_start_head(s.run, &s.key),
        )
    };
    let write = |bytes: &[u8]| {
        let mut file = std::fs::read(&path).unwrap();
        file[end as usize..][..bytes.len()].copy_from_slice(bytes);
        std::fs::write(&path, file).unwrap();
    };
    let ids = || {
        giong::block_on(async {
            let j = FileJournal::open_with(&path, SMALL).unwrap();
            let all = unfinished(&j).await.unwrap();
            let ids: Vec<String> = all.iter().map(|w| w.0.to_string()).collect();
            (ids.join(" "), j.cut_on_open())
        })
    };

    let commit = record(key, COMMIT, &end.to_le_bytes());
    let batch = [started(2), started(3), commit].concat();
    write(&batch);
    assert_eq!(ids(), ("w/1 w/2 w/3".to_owned(), 0), "a valid batch");

    // One whose commit record tells of another batch, or more than of this, is
    // none that the journal wrote, and nothing that a crash leaves either.
    let valid = std::fs::read(&path).unwrap();
    for body in [
        (end + 1).to_le_bytes().to_vec(),
        [end, 0].map(u64::to_le_bytes).concat(),
    ] {
        write(&[started(2), started(3), record(key, COMMIT, &body)].concat());
        let before = std::fs::read(&path).unwrap();
        let e = FileJournal::open_with(&path, SMALL).expect_err("no batch of this place");
        assert!(e.message().contains("cannot be read"), "{e}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::write(&path, &valid).unwrap();
    }

    flip(&path, end + 10);
    // Cut up to the last byte that is not zero: a check may end with one.
    let torn = |bytes: &[u8]| bytes.iter().rposition(|&b| b != 0).unwrap() as u64 + 1;
    assert_eq!(ids(), ("w/1".to_owned(), torn(&batch)));
    write(&started(4));
    assert_eq!(ids(), ("w/1".to_owned(), torn(&started(4))));
}

/// Damage that comes while the journal is open is found when the record is
/// read, and not carried into a new file under a new check. It holds up no
/// other workflow.
#[test]
fn damage_under_an_open_journal_is_not_passed_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let ids = 1..=3u64;
    let (from, ends) = giong::block_on(async {
        let j = FileJournal::open_with(&path, NO_REWRITE).unwrap();
        let from = j.size().0;
        let mut ends = Vec::new();
        for id in ids.clone() {
            j.start(start(id, &[5; 1000])).await.unwrap();
            ends.push(j.size().0);
        }
        let m = message(1, "t", None, &[6; 1000]);
        assert!(j.send(m).await.unwrap());
        (from, ends)
    });
    giong::block_on(async {
        let j = FileJournal::open_with(&path, NO_REWRITE).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let set = |at: u64, byte: u8| {
            use std::io::{Seek, SeekFrom, Write};
            (&f).seek(SeekFrom::Start(at)).unwrap();
            (&f).write_all(&[byte]).unwrap();
        };
        set(from + 500, 0);
        // Workflow 1 cannot be read; it is asked for again, and last.
        let names = ["w".to_owned()];
        let e = j.claim(&names, 10).await.unwrap_err();
        assert_eq!(e.code(), Code::DurableJournal);
        assert!(e.message().contains("fails its check"), "{e}");
        let claimed = j.claim(&names, 10).await.unwrap();
        let keys: Vec<&str> = claimed.iter().map(|l| &*l.start.key).collect();
        assert_eq!(keys, ["w/2", "w/3"]);
        assert!(j.claim(&names, 10).await.is_err());
        let e = j.gc.backend().rewrite().await.unwrap_err();
        assert!(e.message().contains("fails its check"), "{e}");
        assert!(!dir.path().join("j.new").exists(), "removed again");
        // The rewrite failed, and nothing else.
        j.start(start(4, b"on")).await.unwrap();
        let (_, data) = j.receive(&start(1, b"").key, "t").await.unwrap().unwrap();
        assert_eq!(data, [6; 1000]);
        // Whole again, it is claimed, and the log written anew.
        set(from + 500, 5);
        assert_eq!(j.claim(&names, 10).await.unwrap().len(), 1);
        assert_eq!(j.claim(&names, 10).await.unwrap().len(), 0);
        // A record that is not copied, whose length goes past one that is.
        let commit = ends[0] - COMMIT_SIZE;
        let length = |n: u64| {
            let bytes = (n as u32 - (LEN + CHECK) as u32).to_le_bytes();
            (commit..).zip(bytes).for_each(|(at, b)| set(at, b));
        };
        for wrong in [ends[1] - commit, 2 * ends[2]] {
            length(wrong);
            let e = j.gc.backend().rewrite().await.unwrap_err();
            assert!(e.message().contains("does not hold every record"), "{e}");
        }
        length(COMMIT_SIZE);
        let old = key(&j);
        j.gc.backend().rewrite().await.unwrap();
        assert_ne!(key(&j), old);
        let all = unfinished(&j).await.unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0], one(1, &[5; 1000], &[]));
    });
}

fn fail_next(j: &FileJournal, call: Call) {
    j.gc.backend().disk.fail.set(Some(call));
}

/// After a failed write or sync the file is opened and read again before
/// anything more is written: another sync could succeed although the kernel
/// dropped what the first one could not write.
#[test]
fn a_failed_write_or_sync_is_recovered_from() {
    for call in [Call::Write, Call::Sync] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j");
        let s = start(1, b"a");
        giong::block_on(async {
            let j = FileJournal::open_with(&path, SMALL).unwrap();
            j.start(s.clone()).await.unwrap();
            let end = j.size().0;
            fail_next(&j, call);
            j.append(&s, step(1, b"b")).await.unwrap_err();
            // Known is what was acknowledged.
            assert_eq!(unfinished(&j).await.unwrap(), [one(1, b"a", &[])]);
            // It cannot be opened: nothing is written, and it is not tried
            // for each append.
            let away = dir.path().join("away");
            std::fs::rename(&path, &away).unwrap();
            for _ in 0..3 {
                let e = j.append(&s, step(1, b"c")).await.unwrap_err();
                assert!(e.message().contains("opening it again did too"), "{e}");
                assert!(!path.exists());
            }
            std::fs::rename(&away, &path).unwrap();
            j.append(&s, step(1, b"c")).await.unwrap_err();
            giong::time::sleep(Duration::from_millis(1010)).await;
            j.gc.backend().disk.trace.borrow_mut().clear();
            let again = j.append(&s, step(1, b"c")).await;
            let first = if call == Call::Sync {
                // The batch was written and may have reached the disk: it is
                // written again and synced before anyone learns of it.
                assert_eq!(again.unwrap_err().code(), Code::DurableConflict);
                let trace = j.gc.backend().disk.trace.borrow();
                let mut calls = trace.iter().filter(|e| match e {
                    Event::Write(_, at, _) => *at >= end,
                    e => matches!(e, Event::Sync(_)),
                });
                assert!(matches!(calls.next(), Some(Event::Write(_, at, _)) if *at == end));
                assert!(calls.any(|e| matches!(e, Event::Sync(_))));
                b"b"
            } else {
                again.unwrap();
                b"c"
            };
            // Once: it is not opened again for each batch from now on.
            let trace = &j.gc.backend().disk.trace;
            trace.borrow_mut().clear();
            j.append(&s, step(2, b"d")).await.unwrap();
            {
                let trace = trace.borrow();
                let once = matches!(trace[..], [Event::Write(..), Event::Sync(_)]);
                assert!(once, "{trace:?}");
            }
            let want = one(1, b"a", &[step(1, first), step(2, b"d")]);
            assert_eq!(unfinished(&j).await.unwrap(), std::slice::from_ref(&want));
            let size = j.size();
            drop(j);
            let j = FileJournal::open_with(&path, SMALL).unwrap();
            assert_eq!((j.size(), j.cut_on_open()), (size, 0));
            assert_eq!(unfinished(&j).await.unwrap(), [want]);
        });
    }
}

/// A file that lost what was acknowledged is not gone on with, though it
/// looks whole.
#[test]
fn a_log_cut_behind_an_open_journal_is_not_gone_on_with() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    giong::block_on(async {
        let j = FileJournal::open_with(&path, SMALL).unwrap();
        j.start(start(1, b"a")).await.unwrap();
        let end = j.size().0;
        j.start(start(2, b"b")).await.unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(end).unwrap();
        // Whoever reads what was there hears of it, and does not read on for
        // ever.
        let cut = start(2, b"").key;
        let reads = async { (j.input(&cut).await, j.gc.backend().rewrite().await) };
        let reads = giong::time::timeout(Duration::from_secs(20), reads).await;
        let (read, copied) = reads.expect("it reads on");
        for e in [read.unwrap_err(), copied.unwrap_err()] {
            assert!(e.message().contains("fails its check"), "{e}");
        }
        fail_next(&j, Call::Sync);
        // A batch with nothing to write.
        assert!(!j.send(message(7, "t", None, b"")).await.unwrap());
        assert!(j.gc.backend().disk.fail.get().is_some(), "nothing to write");
        fail_next(&j, Call::Write);
        j.start(start(3, b"c")).await.unwrap_err();
        let e = j.start(start(3, b"c")).await.unwrap_err();
        assert!(e.message().contains("ends before the last batch"), "{e}");
    });
}

/// A rewrite that fails at any of its calls loses nothing, and the journal
/// goes on.
#[test]
fn a_rewrite_that_fails_anywhere_loses_nothing() {
    let calls = [Call::Write, Call::Sync, Call::Rename, Call::Renamed];
    for call in calls.into_iter().chain([Call::SyncDir]) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j");
        let s = start(0, &[7; 500]);
        let mut want = one(0, &[7; 500], &[step(1, b"before")]);
        giong::block_on(async {
            let j = FileJournal::open_with(&path, NO_REWRITE).unwrap();
            j.start(s.clone()).await.unwrap();
            j.append(&s, step(1, b"before")).await.unwrap();
            for id in 1..20 {
                let s = start(id, &[id as u8; 500]);
                j.start(s.clone()).await.unwrap();
                j.append(&s, finish(1, b"")).await.unwrap();
            }
            // What somebody left where the new log is written is not in the way.
            std::fs::write(dir.path().join("j.new"), b"left").unwrap();
            fail_next(&j, call);
            match j.gc.backend().rewrite().await {
                // The path names the new log, whatever the answer was.
                Ok(()) => assert_eq!(call, Call::Renamed),
                Err(e) => {
                    let e = e.message();
                    assert!(e.contains("a fault of the test"), "{call:?}: {e}");
                    assert_ne!(call, Call::Renamed);
                }
            }
            let trace = &j.gc.backend().disk.trace;
            trace.borrow_mut().clear();
            for seq in 2..4 {
                j.append(&s, step(seq, b"after")).await.unwrap();
                want.2.push(step(seq, b"after"));
            }
            // A rename that a crash may undo is not built on: which file the
            // path names is made durable first.
            let durable = |e: &Event| matches!(e, Event::SyncDir);
            let made = trace.borrow().iter().any(durable);
            assert_eq!(made, call == Call::SyncDir, "{call:?}");
            assert_eq!(unfinished(&j).await.unwrap(), std::slice::from_ref(&want));
            assert!(!dir.path().join("j.new").exists());
        });
        giong::block_on(async {
            let j = FileJournal::open_with(&path, SMALL).unwrap();
            assert_eq!(unfinished(&j).await.unwrap(), [want]);
            for id in 1..20 {
                let out = j.outcome(&start(id, b"").key).await.unwrap();
                assert_eq!(out.unwrap(), b"");
            }
        });
    }
}

/// The log is written anew when most of it is dead, without anyone asking.
/// When that fails, appends go on, it is not tried for each of them, and the
/// next `forget` says why.
#[test]
fn a_log_mostly_dead_is_written_anew() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let blocked = dir.path().join("j.new");
    giong::block_on(async {
        let j = FileJournal::open_with(&path, SMALL).unwrap();
        let through = async |id: u64| {
            let s = start(id, b"in");
            j.start(s.clone()).await.unwrap();
            j.append(&s, step(1, &[1; 900])).await.unwrap();
            assert!(j.send(message(id, "t", None, &[2; 90])).await.unwrap());
            j.append(&s, finish(2, b"out")).await.unwrap();
            j.gc.idle().await;
        };
        let mut largest = 0;
        for id in 0..200 {
            let (file, (size, live)) = (key(&j), j.size());
            through(id).await;
            largest = largest.max(j.size().0);
            // Not before: each rewrite copies all that lives.
            let dead = size - live + 1200;
            let early = key(&j) != file && dead < live.max(SMALL.rewrite_after);
            assert!(!early, "{size} bytes, {live} live");
            let allocated = j.gc.backend().allocated.get();
            assert_eq!(allocated, path.metadata().unwrap().len());
            assert_eq!(
                j.outcome(&start(id, b"").key).await.unwrap().unwrap(),
                b"out"
            );
        }
        let (size, live) = j.size();
        // A start and a finish each: no step, no message.
        assert!(live < 200 * 130, "{live} bytes live");
        assert!(largest < 2 * live + 6000, "{largest} bytes at most");
        assert!(size <= largest);
        assert_eq!(j.forget(Duration::ZERO, 1).await.unwrap(), 1);

        // The temporary file cannot be made: a directory is in its place.
        std::fs::create_dir(&blocked).unwrap();
        let old = key(&j);
        let mut id = 200;
        while j.gc.backend().rewrite_failed.borrow().is_none() {
            through(id).await;
            id += 1;
        }
        let failed_at = j.size().0;
        j.gc.backend().rewrite_failed.take();
        through(id).await;
        assert!(
            j.gc.backend().rewrite_failed.borrow().is_none(),
            "not at once"
        );
        while j.gc.backend().rewrite_failed.borrow().is_none() {
            id += 1;
            through(id).await;
        }
        assert!(j.size().0 >= failed_at + SMALL.rewrite_after);
        assert_eq!(key(&j), old);
        let e = j.forget(Duration::ZERO, 1).await.unwrap_err();
        assert_eq!(e.code(), Code::DurableJournal);
        assert_eq!(j.forget(Duration::ZERO, 1).await.unwrap(), 1);
        std::fs::remove_dir(&blocked).unwrap();
        j.forget(Duration::ZERO, 1000).await.unwrap();
        while key(&j) == old {
            id += 1;
            through(id).await;
        }
        assert!(j.size().0 < failed_at);
        // Opened again, it knows as much: also which number a message gets
        // next, though none is left in it.
        j.gc.backend().rewrite().await.unwrap();
        let opened_again = |copy: &str| {
            let copy = dir.path().join(copy);
            std::fs::copy(&path, &copy).unwrap();
            let copy = FileJournal::open_with(&copy, SMALL).unwrap();
            assert_eq!(copy.size(), j.size());
            let next = |j: &FileJournal| j.gc.backend().look(|index| index.next_message);
            assert_eq!(next(&copy).1, next(&j).1);
        };
        opened_again("one");
        // How long it was when that failed is forgotten.
        for _ in 0..10 {
            id += 1;
            through(id).await;
        }
        let (size, live) = j.size();
        assert!(size < 2 * live + 6000, "{size} bytes, {live} live");
        opened_again("another");
    });
}

/// A journal that has the name of another's temporary file stays: it is
/// neither removed when that one is opened nor overwritten by its rewrite.
#[test]
fn a_journal_named_as_a_temporary_file_stays() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name| dir.path().join(name);
    let of_its_own = |e: Error| {
        assert_eq!(e.code(), Code::DurableJournal);
        assert!(e.message().contains("a journal of its own"), "{e}");
    };
    giong::block_on(async {
        let first = FileJournal::open_with(&path("first"), SMALL).unwrap();
        for name in ["first.new", "second.new"] {
            let j = FileJournal::open_with(&path(name), SMALL).unwrap();
            j.start(start(1, b"mine")).await.unwrap();
        }
        of_its_own(first.gc.backend().rewrite().await.unwrap_err());
        first.start(start(2, b"goes on")).await.unwrap();
        of_its_own(FileJournal::open(path("second")).err().unwrap());
        for name in ["first.new", "second.new"] {
            let j = FileJournal::open_with(&path(name), SMALL).unwrap();
            assert_eq!(unfinished(&j).await.unwrap(), [one(1, b"mine", &[])]);
        }
    });
}

/// Work on many records that reads nothing lets the worker's other tasks run
/// all the same.
#[test]
fn a_look_at_many_workflows_lets_others_run() {
    use std::future::{poll_fn, Future};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    giong::block_on(async {
        let j = FileJournal::open_with(&path, SMALL).unwrap();
        for id in 0..20 {
            j.start(start(id, b"")).await.unwrap();
        }
    });
    giong::block_on(async {
        let j = FileJournal::open_with(&path, SMALL).unwrap();
        let names = ["another".to_owned()];
        let mut claim = Box::pin(j.claim(&names, 1));
        let mut turns = 0;
        let claimed = poll_fn(|cx| {
            turns += 1;
            claim.as_mut().poll(cx)
        });
        assert_eq!(claimed.await.unwrap().len(), 0);
        assert!(turns > 10, "{turns} turns");
    });
}

/// Starts and finishes workflow `id`, and writes the log anew.
async fn rewrite_after(j: &FileJournal, id: u64) {
    let s = start(id, &[1; 500]);
    j.start(s.clone()).await.unwrap();
    j.append(&s, step(1, &[1; 5000])).await.unwrap();
    let old = key(j);
    j.append(&s, finish(2, b"")).await.unwrap();
    j.gc.idle().await;
    assert!(key(j) != old, "not written anew");
}

/// A journal that was opened outside a runtime starts its writer with an
/// append, whoever makes that one: the file is written under the grants it was
/// opened under, and not under theirs. The last append of these has the log
/// written anew.
#[cfg(unix)]
#[test]
fn a_caller_under_a_narrow_grant_fails_no_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let j = FileJournal::open_with(&dir.path().join("j"), SMALL).unwrap();
    let nothing = giong::grant::Grant::builder("nothing").build().unwrap();
    giong::block_on(nothing.scope(|| rewrite_after(&j, 1)));
}

/// The journal is the file its path led to when it was opened, whatever the
/// path leads to later.
#[test]
fn a_relative_path_means_what_it_meant_when_opened() {
    // No other test of this binary uses a relative path.
    let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::env::set_current_dir(dir.path()).unwrap();
    giong::block_on(async {
        let j = FileJournal::open_with(Path::new("j"), SMALL).unwrap();
        std::env::set_current_dir(other.path()).unwrap();
        rewrite_after(&j, 1).await;
        j.start(start(2, b"later")).await.unwrap();
    });
    assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 0);
    giong::block_on(async {
        let j = FileJournal::open_with(&dir.path().join("j"), SMALL).unwrap();
        assert_eq!(unfinished(&j).await.unwrap(), [one(2, b"later", &[])]);
    });
}

/// A link to the journal is another name of the same one: they are not both
/// opened, and a rewrite replaces the file, not the link.
#[cfg(unix)]
#[test]
fn a_link_is_a_name_of_the_same_journal() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("disk");
    std::fs::create_dir(&real).unwrap();
    // One relative and through another, to a file that is not there yet.
    let (link, link2) = (dir.path().join("link"), dir.path().join("link2"));
    symlink("disk/j", &link).unwrap();
    symlink(&link, &link2).unwrap();
    giong::block_on(async {
        let j = FileJournal::open_with(&link2, SMALL).unwrap();
        for name in [&link, &link2, &real.join("j")] {
            let e = FileJournal::open_with(name, SMALL).err().unwrap();
            assert!(e.message().contains("open in another journal"), "{e}");
        }
        rewrite_after(&j, 1).await;
        j.start(start(2, b"later")).await.unwrap();
    });
    for name in [&link, &link2] {
        assert!(std::fs::symlink_metadata(name).unwrap().is_symlink());
    }
    giong::block_on(async {
        let j = FileJournal::open_with(&real.join("j"), SMALL).unwrap();
        assert_eq!(unfinished(&j).await.unwrap(), [one(2, b"later", &[])]);
    });
    // Links that lead nowhere.
    let round = dir.path().join("round");
    symlink(&round, &round).unwrap();
    assert!(FileJournal::open_with(&round, SMALL).is_err());
    assert!(FileJournal::open_with(Path::new(""), SMALL).is_err());
    assert!(FileJournal::open_with(&dir.path().join("no/j"), SMALL).is_err());
}

/// Under a capability grant a journal is opened where the grant allows
/// writing, and its files stay in that directory, whatever is where it was. So
/// do those of a journal in a directory further down, which the grant could
/// put another in the place of.
#[cfg(unix)]
#[test]
fn under_a_grant_the_files_are_where_it_allows_writing() {
    use giong::grant::{Access, Grant};
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let at = |name: &str| root.join(name);
    std::fs::create_dir_all(at("own/down/here")).unwrap();
    std::fs::create_dir(at("others")).unwrap();
    symlink(at("others/j"), at("own/link")).unwrap();
    let files = |name| {
        let entries = std::fs::read_dir(at(name)).unwrap();
        let mut names: Vec<_> = entries.map(|e| e.unwrap().file_name()).collect();
        names.sort();
        names
    };
    let grant = |access| {
        let grant = Grant::builder("tenant").files(at("own"), access);
        grant.build().unwrap()
    };
    let refused = |name: &str| {
        let e = FileJournal::open(at(name)).unwrap_err();
        assert_eq!(e.code(), Code::GrantDenied, "{e}");
        assert!(giong::grant::is_refusal(&e), "{e}");
    };
    giong::block_on(grant(Access::ReadOnly).scope(|| async { refused("own/j") }));
    assert_eq!(files("own"), ["down", "link"]);
    let work = async {
        let j = FileJournal::open_with(&at("own/down/here/j"), SMALL).unwrap();
        j.start(start(1, b"a")).await.unwrap();
        rewrite_after(&j, 2).await;
        drop(j);
        assert_eq!(files("own/down/here"), ["j", "j.lock"]);
        refused("others/j");
        refused("own/link");
        let j = FileJournal::open_with(&at("own/j"), SMALL).unwrap();
        let s = start(1, b"a");
        j.start(s.clone()).await.unwrap();
        std::fs::rename(at("own"), at("moved")).unwrap();
        symlink("others", at("own")).unwrap();
        // It opens the file again.
        fail_next(&j, Call::Write);
        j.append(&s, step(1, b"b")).await.unwrap_err();
        j.append(&s, step(1, b"c")).await.unwrap();
        rewrite_after(&j, 2).await;
    };
    giong::block_on(grant(Access::ReadWrite).scope(|| work));
    assert_eq!(files("others"), [""; 0]);
    assert_eq!(files("moved"), ["down", "j", "j.lock", "link"]);
    giong::block_on(async {
        let j = FileJournal::open_with(&at("moved/j"), SMALL).unwrap();
        let all = unfinished(&j).await.unwrap();
        assert_eq!(all, [one(1, b"a", &[step(1, b"c")])]);
    });
}

/// Who may not read the journal may not read the one that takes its place.
#[cfg(unix)]
#[test]
fn a_rewrite_keeps_the_mode() {
    use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    giong::block_on(async {
        let j = FileJournal::open_with(&path, SMALL).unwrap();
        for (id, mode) in [(1, 0o600), (2, 0o640), (3, 0o666)] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            // Only root may give a file away.
            let owner = chown(&path, Some(id), Some(id + 1)).is_ok();
            let before = std::fs::metadata(&path).unwrap();
            rewrite_after(&j, u64::from(id)).await;
            let after = std::fs::metadata(&path).unwrap();
            assert_ne!(after.ino(), before.ino());
            assert_eq!(after.mode() & 0o7777, mode);
            assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
            assert!(!owner || after.uid() == id);
        }
        // Nor for the moment before it is like the other.
        let new = dir.path().join("j.new");
        let at = giong::companion::EntryAt::new(&new, "make").unwrap();
        let made = log::of_nobody_else(&at).unwrap().metadata().unwrap();
        assert_eq!(made.mode() & 0o077, 0);
        // With the other one gone, there is nothing to be like.
        std::fs::remove_file(&new).unwrap();
        std::fs::remove_file(&path).unwrap();
        j.gc.backend().rewrite().await.unwrap_err();
        assert!(!new.exists());
    });
}

/// Where the new file cannot have the old one's group, what that group could
/// do is not for the group that the file has instead.
#[cfg(unix)]
#[test]
fn another_group_does_not_get_the_rights_of_the_old_one() {
    use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
    let test = || {
        let dir = tempfile::tempdir().unwrap();
        let at = |name| dir.path().join(name);
        std::fs::write(at("old"), b"").unwrap();
        // Root may set any group: for it, a group that nobody is in, and
        // from here on this thread is not root any more. For anyone else a
        // directory of root's.
        let old = if chown(at("old"), None, Some(54_321)).is_err() {
            Path::new("/").to_owned()
        } else if cfg!(target_os = "linux") {
            for (path, mode) in [(dir.path(), 0o777), (&at("old"), 0o664)] {
                let mode = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(path, mode).unwrap();
            }
            // SAFETY: a number is all it takes, and it is for this thread
            // only, which ends with the test.
            #[cfg(target_os = "linux")]
            unsafe {
                libc::setfsuid(65_534)
            };
            at("old")
        } else {
            return;
        };
        let old = std::fs::metadata(old).unwrap();
        let new = std::fs::File::create(at("new")).unwrap();
        if new.metadata().unwrap().gid() == old.gid() {
            return;
        }
        super::log::like(&old, &new).unwrap();
        let new = new.metadata().unwrap();
        assert_ne!(new.gid(), old.gid());
        assert_ne!(old.mode() & 0o070, 0);
        assert_eq!(new.mode() & 0o7777, old.mode() & 0o7707);
    };
    std::thread::spawn(test).join().unwrap();
}

/// A batch the disk has no room for does not keep what room there was.
#[test]
fn a_batch_that_does_not_fit_gives_the_space_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let len = || std::fs::metadata(&path).unwrap().len();
    giong::block_on(async {
        let j = FileJournal::open_with(&path, NO_REWRITE).unwrap();
        let s = start(1, b"a");
        j.start(s.clone()).await.unwrap();
        let disk = &j.gc.backend().disk;
        let before = len();
        disk.spared.set(50);
        fail_next(&j, Call::Write);
        j.append(&s, step(1, &[1; 20_000])).await.unwrap_err();
        assert_eq!(disk.fail.get(), None);
        assert_eq!(len(), before);
        j.append(&s, step(1, b"small")).await.unwrap();
        assert_eq!(len(), before);
        // There is room for the batch, and not for all that is asked for.
        disk.spared.set(140);
        fail_next(&j, Call::Write);
        j.append(&s, step(2, &[2; 20_000])).await.unwrap();
        assert_eq!(disk.fail.get(), None);
        assert_eq!(len(), before + 14_000);
        let want = one(1, b"a", &[step(1, b"small"), step(2, &[2; 20_000])]);
        assert_eq!(unfinished(&j).await.unwrap(), std::slice::from_ref(&want));
        drop(j);
        let j = FileJournal::open_with(&path, NO_REWRITE).unwrap();
        assert_eq!(unfinished(&j).await.unwrap(), [want]);
    });
}

/// A write that was given up on may land at any time until the kernel is done
/// with it: nothing else writes to the file before that.
#[test]
fn nobody_writes_while_a_write_is_on_its_way() {
    use std::future::{poll_fn, Future};
    use std::task::Poll;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    giong::block_on(async {
        let begin = async |j: &FileJournal| {
            let log = j.gc.backend();
            let (file, _) = log.look(|_| ());
            let mut write = Box::pin(log.disk.write(&file, vec![0; 100], j.size().0));
            let began = poll_fn(|cx| Poll::Ready(write.as_mut().poll(cx).is_pending())).await;
            assert!(began);
        };
        // The next journal does not get the file.
        let j = FileJournal::open_with(&path, SMALL).unwrap();
        begin(&j).await;
        drop(j);
        let e = FileJournal::open_with(&path, SMALL).err().unwrap();
        assert!(e.message().contains("open in another journal"), "{e}");
        let mut j = None;
        for _ in 0..10_000 {
            j = FileJournal::open_with(&path, SMALL).ok();
            if j.is_some() {
                break;
            }
            giong::time::sleep(Duration::from_millis(1)).await;
        }
        let j = j.expect("the write never ended");

        // Nor does this one read it to go on with it.
        fail_next(&j, Call::Write);
        j.start(start(1, b"")).await.unwrap_err();
        begin(&j).await;
        let e = j.gc.backend().reopen().unwrap_err();
        assert!(e.message().contains("has not ended yet"), "{e}");
        while j.gc.backend().disk.is_writing() {
            giong::time::sleep(Duration::from_millis(1)).await;
        }
        j.gc.backend().reopen().unwrap();
        j.start(start(1, b"")).await.unwrap();
    });
}

/// A process that is being started has a copy of every descriptor for a
/// moment, and that must not keep a closed journal's file locked.
#[cfg(unix)]
#[test]
fn a_process_being_started_does_not_hold_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    giong::block_on(async {
        let j = FileJournal::open_with(&path, SMALL).unwrap();
        let copy = j.gc.backend().disk.copy_of_lock();
        assert!(FileJournal::open_with(&path, SMALL).is_err());
        drop(j);
        FileJournal::open_with(&path, SMALL).unwrap();
        drop(copy);
    });
}

/// On io_uring a rewrite, for which all appends wait, does not wait for the
/// blocking threads, which may all be waiting for the journal.
#[cfg(target_os = "linux")]
#[test]
fn a_rewrite_needs_no_blocking_thread() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let one_thread = giong::Builder::new().max_blocking_threads(1);
    let rewritten = one_thread.block_on(async {
        if giong::driver_kind() != giong::DriverKind::IoUring {
            return Ok(());
        }
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let busy = giong::spawn_blocking(move || {
            let _ = wait.recv();
        });
        let j = FileJournal::open_with(&path, SMALL).unwrap();
        let rewrite = rewrite_after(&j, 1);
        let rewrite = giong::time::timeout(Duration::from_secs(20), rewrite).await;
        drop(done);
        busy.await.unwrap();
        rewrite
    });
    rewritten.unwrap().expect("it waits for the thread");
}

/// More records at a time than are applied, or looked at, in one go.
#[test]
fn a_batch_of_thousands_is_there_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    giong::block_on(async {
        let j = Rc::new(FileJournal::open_with(&path, Limits::default()).unwrap());
        let all: Vec<_> = (0..3000).map(|id| start(id, b"")).collect();
        let done = batch(&j, all.iter().cloned().map(Op::Start).collect()).await;
        assert!(done.iter().all(|r| r.is_ok()));
        let end = |s: &Start| Op::Entry(s.key.clone(), s.run, finish(1, b""));
        let done = batch(&j, all[500..].iter().map(end).collect()).await;
        assert!(done.iter().all(|r| r.is_ok()));
        assert_eq!(unfinished(&j).await.unwrap().len(), 500);
        a_later_millisecond().await;
        assert_eq!(j.forget(Duration::ZERO, 9000).await.unwrap(), 2500);
        j.gc.backend().rewrite().await.unwrap();
        // The ids can be used again, next to those of before.
        let again = |id: u64| Start {
            run: 2 << 80 | u128::from(id),
            ..start(id, b"again")
        };
        let done = batch(&j, (0..3000).map(again).map(Op::Start).collect()).await;
        let refused = done.iter().filter(|r| r.is_err()).count();
        assert_eq!(refused, 500);
        drop(j);
        let j = FileJournal::open(&path).unwrap();
        let there = unfinished(&j).await.unwrap();
        assert_eq!(there.len(), 3000);
        assert_eq!(there.iter().filter(|w| w.1 == b"again").count(), 2500);
    });
}

/// Values are read from where they were when the reading began, though the
/// log is written anew, and they move, all the time.
#[test]
fn what_is_read_during_a_rewrite_is_right() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    giong::block_on(async {
        let j = Rc::new(FileJournal::open_with(&path, NO_REWRITE).unwrap());
        let mut want = Vec::new();
        for id in 0..40u64 {
            let (s, value) = (start(id, &[id as u8; 700]), [id as u8; 300]);
            j.start(s.clone()).await.unwrap();
            j.append(&s, step(1, &value)).await.unwrap();
            if id % 2 == 0 {
                // So that the others move.
                j.append(&s, finish(2, b"")).await.unwrap();
            } else {
                want.push(one(id, &s.input, &[step(1, &value)]));
            }
        }
        a_later_millisecond().await;
        assert_eq!(j.forget(Duration::ZERO, 5).await.unwrap(), 5);
        let rewrites = {
            let j = j.clone();
            giong::spawn(async move {
                for _ in 0..10 {
                    j.gc.backend().rewrite().await.unwrap();
                    j.forget(Duration::ZERO, 1).await.unwrap();
                }
            })
        };
        let mut reads = 0;
        while !rewrites.is_finished() {
            assert!(unfinished(&j).await.unwrap() == want);
            reads += 1;
        }
        rewrites.await.unwrap();
        assert!(reads > 1);
        assert!(unfinished(&j).await.unwrap() == want);
    });
}

/// Runs `ops` in one batch, and gives their answers.
async fn batch(j: &Rc<FileJournal>, ops: Vec<Op>) -> Vec<Result<(), Error>> {
    let appends: Vec<_> = ops
        .into_iter()
        .map(|op| {
            let j = j.clone();
            giong::spawn(async move { j.gc.append(op).await })
        })
        .collect();
    let mut answers = Vec::new();
    for a in appends {
        answers.push(a.await.unwrap());
    }
    answers
}

/// A batch that fits in one piece is one write and one sync, however many
/// records it has.
#[test]
fn a_batch_is_written_and_synced_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    giong::block_on(async {
        let j = Rc::new(FileJournal::open_with(&path, Limits::default()).unwrap());
        // The file is grown with the first batch.
        j.start(start(0, b"")).await.unwrap();
        let trace = &j.gc.backend().disk.trace;
        trace.borrow_mut().clear();
        let done = batch(&j, (1..100).map(|id| Op::Start(start(id, b""))).collect()).await;
        assert!(done.iter().all(|r| r.is_ok()));
        let trace = trace.borrow();
        assert!(
            matches!(trace[..], [Event::Write(..), Event::Sync(_)]),
            "{trace:?}"
        );
    });
}

/// So are the start and the end of a workflow that took no step.
#[test]
fn a_start_and_its_finish_are_written_and_synced_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    giong::block_on(async {
        let j = FileJournal::open_with(&path, Limits::default()).unwrap();
        // The file is grown with the first batch.
        j.start(start(0, b"")).await.unwrap();
        let trace = &j.gc.backend().disk.trace;
        trace.borrow_mut().clear();
        let whole = j.start_and_finish(start(1, b"a"), finish(1, b"b"));
        whole.await.unwrap();
        // Both are there; the question writes nothing.
        assert_eq!(j.outcome(&start(1, b"").key).await.unwrap().unwrap(), b"b");
        let trace = trace.borrow();
        assert!(
            matches!(trace[..], [Event::Write(..), Event::Sync(_)]),
            "{trace:?}"
        );
    });
}

/// Every sync reaches the kernel. Which one is needed where, the power loss
/// tests say by what the journal asked for; that the kernel was asked shows
/// where it refuses, since what the file is on has no disk.
#[cfg(target_os = "linux")]
#[test]
fn a_sync_is_the_kernels() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    giong::block_on(async {
        let j = FileJournal::open_with(&path, SMALL).unwrap();
        let disk = &j.gc.backend().disk;
        let options = std::fs::OpenOptions::new().write(true).clone();
        let null = || options.open("/dev/null").unwrap();
        let file = LogFile {
            file: giong::fs::File::from_std(null()),
            key: FileKey::random(),
        };
        disk.sync_data(&file).await.unwrap_err();
        disk.sync_all(&file).await.unwrap_err();
        let at = |path: &Path| giong::companion::EntryAt::new(path, "sync").unwrap();
        disk.sync_now(&null(), file.key, &at(&path)).unwrap_err();
        let nowhere = Path::new("/proc/j");
        disk.sync_dir(nowhere).await.unwrap_err();
        let real = options.open(&path).unwrap();
        disk.sync_now(&real, file.key, &at(nowhere)).unwrap_err();
        disk.sync_now(&real, file.key, &at(&path)).unwrap();
        // A name alone is one in the current directory.
        disk.sync_dir(Path::new("j")).await.unwrap();
        disk.sync_now(&real, file.key, &at(Path::new("j"))).unwrap();
    });
}

/// What is asked for in one batch is judged in its order, as if each had a
/// batch of its own.
#[test]
fn a_batch_is_what_its_records_are_one_by_one() {
    let entry = |id: u64, r: Record| Op::Entry(start(id, b"").key, start(id, b"").run, r);
    let delete = || {
        Op::Delete(Delete {
            finished_by: u64::MAX,
            max: usize::MAX,
            deleted: Rc::default(),
        })
    };
    // What there is before, then the batch with the code each gets.
    let again = Start {
        run: 9 << 80,
        ..start(1, b"again")
    };
    let start_again = || Op::Start(again.clone());
    let (taken, conflict) = (Code::DurableAlreadyStarted, Code::DurableConflict);
    let over = Code::DurableNotRunning;
    let once = |topic: &str| Op::Message(message(1, topic, Some("k"), b""));
    let sent = |topic: &str| Op::Message(message(1, topic, None, b""));
    let begin = || Op::Start(start(1, b"a"));
    type Case<'a> = (Vec<Op>, Vec<(Op, Option<Code>)>);
    let cases = || -> Vec<Case> {
        vec![
            (vec![], vec![(begin(), None), (start_again(), Some(taken))]),
            (vec![begin()], vec![(start_again(), Some(taken))]),
            (
                vec![],
                vec![
                    (entry(1, step(1, b"")), Some(conflict)),
                    (sent("a"), Some(over)),
                    (begin(), None),
                    (sent("b"), None),
                    (once("c"), None),
                    (once("d"), None),
                    (entry(1, step(1, b"x")), None),
                    (entry(1, step(1, b"y")), Some(conflict)),
                    (entry(1, finish(2, b"z")), None),
                    (entry(1, step(3, b"")), Some(conflict)),
                    (entry(1, finish(3, b"")), Some(conflict)),
                    (sent("e"), Some(over)),
                    (once("f"), None),
                ],
            ),
            (
                vec![begin(), once("a"), sent("b"), sent("c")],
                vec![
                    (entry(1, taking(1, step(1, b""))), None),
                    // Refused, so it receives nothing.
                    (entry(1, taking(3, step(1, b""))), Some(conflict)),
                    (entry(1, taking(1, step(2, b""))), None),
                    (entry(1, taking(2, step(3, b""))), None),
                    (entry(1, taking(9, step(4, b""))), None),
                    (once("d"), None),
                    (sent("e"), None),
                ],
            ),
            (
                vec![begin(), once("a"), entry(1, finish(1, b""))],
                vec![
                    (once("b"), None),
                    (delete(), None),
                    (delete(), None),
                    (entry(1, step(2, b"")), Some(conflict)),
                    // Still taken: whoever is told so looks, and finds that
                    // it is free by then.
                    (start_again(), Some(taken)),
                ],
            ),
            (
                vec![begin(), once("a"), entry(1, finish(1, b"")), delete()],
                vec![
                    // Of a run that is gone: not of the one that follows.
                    (entry(1, step(1, b"")), Some(conflict)),
                    (start_again(), None),
                    (once("b"), None),
                    (once("b"), None),
                ],
            ),
        ]
    };
    for n in 0..cases().len() {
        let dir = tempfile::tempdir().unwrap();
        let mut held = Vec::new();
        for at_once in [true, false] {
            let path = dir.path().join(at_once.to_string());
            let (before, ops) = cases().swap_remove(n);
            let (ops, want): (Vec<Op>, Vec<Option<Code>>) = ops.into_iter().unzip();
            giong::block_on(async {
                let j = Rc::new(FileJournal::open_with(&path, NO_REWRITE).unwrap());
                for op in before {
                    j.gc.append(op).await.unwrap();
                }
                let end = j.size().0;
                let mut answers = Vec::new();
                if at_once {
                    answers = batch(&j, ops).await;
                    // One commit record, at the end.
                    let bytes = std::fs::read(&path).unwrap();
                    let (file, _) = j.gc.backend().look(|_| ());
                    let last = record(file.key, COMMIT, &end.to_le_bytes());
                    let log = &bytes[..j.size().0 as usize];
                    let wrote = log.len() as u64 > end;
                    assert!(!wrote || log.ends_with(&last), "case {n}");
                } else {
                    for op in ops {
                        answers.push(j.gc.append(op).await);
                    }
                }
                let codes = answers.into_iter().map(|a| a.err().map(|e| e.code()));
                let codes: Vec<_> = codes.collect();
                if at_once {
                    assert_eq!(codes, want, "case {n}");
                }
            });
            giong::block_on(async {
                let j = FileJournal::open_with(&path, NO_REWRITE).unwrap();
                held.push(power_loss::held(&j).await.unwrap());
            });
        }
        // The start in the batch that deletes is the one difference.
        if n != 4 {
            assert_eq!(held[0], held[1], "case {n}");
        }
    }
}

/// `forget` deletes the oldest first, no more than asked for, and none that
/// began after the time it was given.
#[test]
fn forgetting_stops_where_nothing_old_can_follow() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    giong::block_on(async {
        let j = FileJournal::open_with(&path, SMALL).unwrap();
        for id in 0..3000 {
            let s = start(id, b"");
            j.start(s.clone()).await.unwrap();
            if id == 0 {
                assert!(j.send(message(id, "t", Some("k"), b"")).await.unwrap());
            }
            if id != 2 {
                j.append(&s, finish(1, b"")).await.unwrap();
            }
        }
        // Begun in the future, by a clock that was wrong.
        let late = Start {
            run: u128::from(now_ms() + 3_600_000) << 80,
            ..start(5000, b"")
        };
        j.start(late.clone()).await.unwrap();
        j.append(&late, finish(1, b"")).await.unwrap();
        a_later_millisecond().await;
        assert_eq!(j.forget(Duration::from_secs(3600), 10).await.unwrap(), 0);
        assert_eq!(j.forget(Duration::MAX, 10).await.unwrap(), 0);
        assert_eq!(j.forget(Duration::from_secs(1 << 61), 10).await.unwrap(), 0);
        assert_eq!(j.forget(Duration::ZERO, 0).await.unwrap(), 0);
        let key_kept = || {
            let run = start(0, b"").run;
            j.gc.backend().look(|index| index.has_key(run, "k")).1
        };
        assert!(key_kept());
        assert_eq!(j.forget(Duration::ZERO, 10).await.unwrap(), 10);
        assert!(!key_kept());
        let there = async |id: u64| j.input(&start(id, b"").key).await.unwrap().is_some();
        assert!(!there(0).await && there(2).await && !there(10).await && there(11).await);
        // By two in one batch, which count each once.
        let counts = [Rc::default(), Rc::default()];
        let both = counts.clone().map(|deleted| {
            j.gc.append(Op::Delete(Delete {
                finished_by: now_ms(),
                max: 5000,
                deleted,
            }))
        });
        for one in both {
            one.await.unwrap();
        }
        assert_eq!(counts.map(|n| n.get()), [2989, 0]);
        assert!(there(2).await && there(5000).await && !there(2999).await);
        // Up to the time it is given, that millisecond included.
        let delete = Delete {
            finished_by: (late.run >> 80) as u64,
            max: 10,
            deleted: Rc::default(),
        };
        j.gc.append(Op::Delete(delete)).await.unwrap();
        assert!(there(2).await && !there(5000).await);
    });
}

/// An index entry is small: this is what a workflow that is kept costs.
#[test]
fn a_step_in_the_index_takes_sixteen_bytes() {
    assert_eq!(std::mem::size_of::<Step>(), 16);
    assert_eq!(std::mem::size_of::<index::Workflow>(), 48);
}

/// The kind and the length share a number.
#[test]
fn a_step_keeps_its_kind_and_length() {
    for kind in [Kind::Start, Kind::Step, Kind::Finish] {
        for len in [0, 1, (MAX_RECORD - 1) as u32] {
            let s = Step::new(5, 6, kind, len);
            assert_eq!((s.off, s.seq, s.kind(), s.len()), (5, 6, kind, len));
        }
    }
}

/// `Durable` over a journal of small limits: many rewrites in the life of
/// one, with everything still there.
#[test]
fn workflows_live_through_many_rewrites() {
    async fn collect(run: &mut Run<FileJournal>, n: u64) -> Result<Vec<u8>, Failure> {
        let mut all = vec![n as u8];
        for _ in 0..10 {
            let got: Option<u8> = run.recv("n", Duration::from_secs(3600)).await?;
            all.push(got.ok_or_else(|| Failure::new("nothing came"))?);
        }
        Ok(all)
    }
    async fn quick(run: &mut Run<FileJournal>, n: u64) -> Result<u64, Failure> {
        run.step("a", async |_| Ok(vec![1u8; 300])).await?;
        Ok(n)
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j");
    let open = async || {
        let journal = FileJournal::open_with(&path, SMALL).unwrap();
        Durable::builder(journal)
            .workflow("collect", collect)
            .workflow("quick", quick)
            .open()
            .await
            .unwrap()
    };
    let mut keys = Vec::new();
    for life in 0..5u64 {
        giong::block_on(async {
            let d = open().await;
            if life == 0 {
                d.start("collect", 7, &7u64).await.unwrap();
            }
            for n in life * 20..(life + 1) * 20 {
                assert_eq!(d.call::<_, u64>("quick", n, &n).await.unwrap(), n);
                if n % 10 == 9 {
                    d.send("collect", 7, "n", &((n / 10) as u8)).await.unwrap();
                    // The last message ends it: it is not forgotten before
                    // its output was read.
                    if n < 99 {
                        a_later_millisecond().await;
                        d.forget(Duration::ZERO).await.unwrap();
                    }
                }
                keys.push(key(d.journal()));
            }
            if life == 4 {
                let all: Vec<u8> = d.call("collect", 7, &7u64).await.unwrap();
                assert_eq!(all, [7, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
            }
        });
    }
    keys.dedup();
    assert!(keys.len() > 5, "{} rewrites", keys.len() - 1);
}

/// The sync under a workflow's last record fails once: whoever waits for the
/// workflow is told when the record is there, although no poll would find
/// it.
#[test]
fn a_finish_whose_sync_failed_is_told() {
    type FileRun = Run<FileJournal>;
    let dir = tempfile::tempdir().unwrap();
    giong::block_on(async {
        let me: Rc<RefCell<Option<Durable<FileJournal>>>> = Rc::default();
        let of = me.clone();
        let journal = FileJournal::open(dir.path().join("j")).unwrap();
        // Of their own, because all workers of a process tell each other by
        // the key.
        let d = Durable::builder(journal)
            .workflow("sync-child", async move |_: &mut FileRun, _: ()| {
                giong::time::sleep(Duration::from_millis(30)).await;
                if let Some(d) = of.take() {
                    fail_next(d.journal(), Call::Sync);
                }
                Ok(7u32)
            })
            .workflow("sync-parent", async |run: &mut FileRun, _: ()| {
                run.start("sync-child", 1, &()).await?;
                let wait = Duration::from_secs(3600);
                Ok(run.join::<u32>("sync-child", 1, wait).await?)
            })
            .open()
            .await
            .unwrap();
        *me.borrow_mut() = Some(d.clone());
        let joined = d.call::<_, Option<u32>>("sync-parent", 1, &());
        let joined = giong::time::timeout(Duration::from_secs(20), joined).await;
        assert_eq!(joined.expect("nobody told it").unwrap(), Some(7));
        assert!(d.journal().gc.backend().disk.fail.get().is_none());
    });
}

/// The same of a workflow that a call writes whole, start and end at once.
#[test]
fn a_call_whose_sync_failed_is_told() {
    type FileRun = Run<FileJournal>;
    let dir = tempfile::tempdir().unwrap();
    giong::block_on(async {
        let me: Rc<RefCell<Option<Durable<FileJournal>>>> = Rc::default();
        let of = me.clone();
        let journal = FileJournal::open(dir.path().join("j")).unwrap();
        let d = Durable::builder(journal)
            .workflow("whole-sync-child", async move |_: &mut FileRun, _: ()| {
                // Run again, it writes when the first write is there after all.
                giong::time::sleep(Duration::from_millis(30)).await;
                if let Some(d) = of.take() {
                    fail_next(d.journal(), Call::Sync);
                }
                Ok(7u32)
            })
            .workflow("whole-sync-parent", async |run: &mut FileRun, _: ()| {
                let wait = Duration::from_secs(3600);
                Ok(run.join::<u32>("whole-sync-child", 1, wait).await?)
            })
            .open()
            .await
            .unwrap();
        *me.borrow_mut() = Some(d.clone());
        d.start("whole-sync-parent", 1, &()).await.unwrap();
        giong::time::sleep(Duration::from_millis(100)).await;
        let called = d.call::<_, u32>("whole-sync-child", 1, &()).await;
        assert_eq!(called.unwrap(), 7);
        assert!(d.journal().gc.backend().disk.fail.get().is_none());
        let joined = d.call::<_, Option<u32>>("whole-sync-parent", 1, &());
        let joined = giong::time::timeout(Duration::from_secs(20), joined).await;
        assert_eq!(joined.expect("nobody told it").unwrap(), Some(7));
    });
}
