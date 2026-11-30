//! Durable sleep, messages and version counts, on the in-memory journal.

use std::time::{Duration, Instant};

use giong_durable::{Durable, Journal, Kind, MemoryJournal, Run, Versions};

/// The journal after a crash: the same records and messages, nothing else.
fn crashed(d: &Durable<MemoryJournal>) -> Durable<MemoryJournal> {
    Durable::new(
        MemoryJournal::with_entries(d.journal().entries()).with_messages(d.journal().messages()),
    )
}

fn take(runs: &mut Vec<Run<MemoryJournal>>, id: u64) -> Run<MemoryJournal> {
    let i = runs.iter().position(|r| r.id() == id).expect("recovered");
    runs.remove(i)
}

#[test]
fn a_sleep_waits_and_its_deadline_survives_a_crash() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        let mut run = d.start(1, &()).await.unwrap();
        let t = Instant::now();
        run.sleep("short", Duration::from_millis(30)).await.unwrap();
        assert!(t.elapsed() >= Duration::from_millis(29));

        // A long sleep, interrupted by the crash: its deadline is recorded.
        let long = giong::time::timeout(
            Duration::from_millis(20),
            run.sleep("long", Duration::from_secs(3600)),
        )
        .await;
        assert!(long.is_err(), "still sleeping");
        drop(run);
        let recorded = d.journal().entries();
        assert_eq!(recorded.len(), 3, "start and two deadlines");

        // Recovered: the deadline comes from the journal, nothing new is
        // recorded, and the workflow is still asleep.
        let d = crashed(&d);
        let mut run = d.recover().await.unwrap().pop().unwrap();
        run.sleep("short", Duration::from_millis(30)).await.unwrap();
        let long = giong::time::timeout(
            Duration::from_millis(20),
            run.sleep("long", Duration::from_secs(3600)),
        )
        .await;
        assert!(long.is_err());
        assert_eq!(d.journal().entries(), recorded);
    });
}

#[test]
fn a_sleep_past_its_deadline_on_recovery_does_not_wait() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        let mut run = d.start(1, &()).await.unwrap();
        run.sleep("now", Duration::ZERO).await.unwrap();
        drop(run);
        let d = crashed(&d);
        let mut run = d.recover().await.unwrap().pop().unwrap();
        // Asked for an hour, but the recorded deadline has passed.
        giong::time::timeout(
            Duration::from_secs(30),
            run.sleep("now", Duration::from_secs(3600)),
        )
        .await
        .expect("no wait")
        .unwrap();
    });
}

#[test]
fn a_message_sent_before_or_while_waiting_is_received_once() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default()).with_poll(Duration::from_secs(3600));
        d.send(1, "approve", &7u64, None).await.unwrap();
        let mut run = d.start(1, &()).await.unwrap();
        let got: Option<u64> = run
            .recv("approve", Duration::from_secs(3600))
            .await
            .unwrap();
        assert_eq!(got, Some(7));
        assert!(d.journal().messages()[0].1, "marked consumed");

        // Sent while the workflow waits, from another task: it wakes at
        // once, although the poll interval is an hour.
        let sender = d.clone();
        let task = giong::spawn(async move {
            giong::time::sleep(Duration::from_millis(20)).await;
            sender.send(1, "approve", &8u64, None).await.unwrap();
        });
        let got: Option<u64> = giong::time::timeout(
            Duration::from_secs(60),
            run.recv("approve", Duration::from_secs(3600)),
        )
        .await
        .expect("woken by the send")
        .unwrap();
        assert_eq!(got, Some(8));
        task.await.unwrap();

        // Another topic does not see them; the timeout gives None.
        let none: Option<u64> = run.recv("other", Duration::from_millis(20)).await.unwrap();
        assert_eq!(none, None);
    });
}

#[test]
fn a_message_recorded_but_not_marked_is_not_received_twice() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        d.send(1, "t", &1u64, None).await.unwrap();
        d.send(1, "t", &2u64, None).await.unwrap();
        let mut run = d.start(1, &()).await.unwrap();
        let got: Option<u64> = run.recv("t", Duration::from_secs(60)).await.unwrap();
        assert_eq!(got, Some(1));
        drop(run);

        // The crash came between the record and the mark: message 1 is in
        // the journal as received, and still waiting.
        let mut messages = d.journal().messages();
        messages[0].1 = false;
        let d = Durable::new(
            MemoryJournal::with_entries(d.journal().entries()).with_messages(messages),
        );
        let mut run = d.recover().await.unwrap().pop().unwrap();
        let first: Option<u64> = run.recv("t", Duration::from_secs(60)).await.unwrap();
        let second: Option<u64> = run.recv("t", Duration::from_secs(60)).await.unwrap();
        let third: Option<u64> = run.recv("t", Duration::from_millis(20)).await.unwrap();
        assert_eq!((first, second, third), (Some(1), Some(2), None));
    });
}

#[test]
fn a_keyed_message_is_stored_once_and_a_workflow_sends_with_its_step_key() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        d.send(2, "t", &1u64, Some("hook-1")).await.unwrap();
        d.send(2, "t", &1u64, Some("hook-1")).await.unwrap();
        assert_eq!(d.journal().messages().len(), 1);

        let mut a = d.start(1, &()).await.unwrap();
        a.send(2, "t", &5u64).await.unwrap();
        drop(a);
        // Workflow 1 runs again from a journal without its send record: the
        // step sends again, with the same key, and nothing is added.
        let entries: Vec<_> = d
            .journal()
            .entries()
            .into_iter()
            .filter(|e| !(e.workflow == 1 && e.kind == Kind::Step))
            .collect();
        let d = Durable::new(
            MemoryJournal::with_entries(entries).with_messages(d.journal().messages()),
        );
        let mut runs = d.recover().await.unwrap();
        let mut a = take(&mut runs, 1);
        a.send(2, "t", &5u64).await.unwrap();
        let sent = d.journal().messages();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].0.key.as_deref(), Some("step 1-1"));

        let mut b = d.start(2, &()).await.unwrap();
        let x: Option<u64> = b.recv("t", Duration::from_secs(60)).await.unwrap();
        let y: Option<u64> = b.recv("t", Duration::from_secs(60)).await.unwrap();
        assert_eq!((x, y), (Some(1), Some(5)));
    });
}

#[test]
fn a_receive_waiting_at_the_crash_keeps_its_deadline() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        let mut run = d.start(1, &()).await.unwrap();
        let waiting = giong::time::timeout(
            Duration::from_millis(20),
            run.recv::<u64>("t", Duration::from_secs(3600)),
        )
        .await;
        assert!(waiting.is_err());
        drop(run);
        let deadline = d.journal().entries().pop().unwrap();
        d.send(1, "t", &9u64, None).await.unwrap();
        let d = crashed(&d);
        let mut run = d.recover().await.unwrap().pop().unwrap();
        let got: Option<u64> = run.recv("t", Duration::from_secs(3600)).await.unwrap();
        assert_eq!(got, Some(9));
        let entries = d.journal().entries();
        assert_eq!(entries[1], deadline, "the deadline was not recorded again");
        assert_eq!(entries.len(), 3);
    });
}

#[test]
fn versions_count_the_unfinished_workflows_on_each_branch() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        for (id, latest) in [(1, 1), (2, 2), (3, 2)] {
            let mut run = d.start(id, &()).await.unwrap();
            run.version("tax", latest).await.unwrap();
        }
        // Not at the change point yet, or past it on old code.
        d.start(4, &()).await.unwrap();
        // Finished workflows are not counted.
        let mut run = d.start(5, &()).await.unwrap();
        run.version("tax", 2).await.unwrap();
        run.finish(()).await.unwrap();
        assert_eq!(
            d.versions("tax").await.unwrap(),
            Versions {
                recorded: vec![(1, 1), (2, 2)],
                unrecorded: 1,
            }
        );
    });
}

#[test]
fn forgetting_a_workflow_deletes_its_messages() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        d.send(1, "t", &1u64, None).await.unwrap();
        d.send(2, "t", &1u64, None).await.unwrap();
        let run = d.start(1, &()).await.unwrap();
        run.finish(()).await.unwrap();
        giong::time::sleep(Duration::from_millis(20)).await;
        let deleted = d.journal().forget(Duration::from_millis(1)).await.unwrap();
        assert_eq!(deleted, 3, "a start, a finish and a message");
        let left = d.journal().messages();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].0.workflow, 2);
    });
}

async fn double(mut child: Run<MemoryJournal>) -> u64 {
    let n: u64 = child.input().unwrap();
    let v = child.step("double", || async move { n * 2 }).await.unwrap();
    child.finish(v).await.unwrap()
}

#[test]
fn a_parent_starts_a_child_and_joins_its_output() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default()).with_poll(Duration::from_secs(3600));
        let mut parent = d.start(1, &()).await.unwrap();
        let child = parent.start_child(2, &21u64).await.unwrap().expect("new");
        // The child finishes on another task: the parent wakes at once,
        // although its poll interval is an hour.
        let task = giong::spawn(async move {
            giong::time::sleep(Duration::from_millis(20)).await;
            double(child).await
        });
        let out: Option<u64> = giong::time::timeout(
            Duration::from_secs(60),
            parent.join(2, Duration::from_secs(3600)),
        )
        .await
        .expect("woken by the finish")
        .unwrap();
        assert_eq!(out, Some(42));
        task.await.unwrap();

        // Replayed: the child is not started again and the output comes
        // from the journal.
        drop(parent);
        let d = crashed(&d);
        let mut runs = d.recover().await.unwrap();
        let mut parent = take(&mut runs, 1);
        assert!(runs.is_empty(), "the child finished");
        assert!(parent.start_child(2, &21u64).await.unwrap().is_none());
        let out: Option<u64> = parent.join(2, Duration::from_secs(3600)).await.unwrap();
        assert_eq!(out, Some(42));
    });
}

#[test]
fn a_child_started_before_a_crash_is_recovered_not_started_again() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        // The crash came after the child's start, before the parent's
        // record of it.
        let parent = d.start(1, &()).await.unwrap();
        drop(d.start(2, &5u64).await.unwrap());
        drop(parent);
        let d = crashed(&d);
        let mut runs = d.recover().await.unwrap();
        let mut parent = take(&mut runs, 1);
        let child = take(&mut runs, 2);
        assert!(parent.start_child(2, &5u64).await.unwrap().is_none());
        double(child).await;
        let out: Option<u64> = parent.join(2, Duration::from_secs(60)).await.unwrap();
        assert_eq!(out, Some(10));

        // A child that does not finish in time gives None.
        let mut other = d.start(3, &()).await.unwrap();
        let _idle = other.start_child(4, &1u64).await.unwrap().expect("new");
        let late: Option<u64> = other.join(4, Duration::from_millis(20)).await.unwrap();
        assert_eq!(late, None);
    });
}
