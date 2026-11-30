use std::cell::Cell;

use giong_durable::{Code, Durable, Error, Journal, MemoryJournal, Run};

async fn three_steps(run: &mut Run<impl Journal>, ran: &Cell<u32>) -> Result<u64, Error> {
    let n: u64 = run.input()?;
    let a = run
        .step("a", || async {
            ran.set(ran.get() + 1);
            n + 1
        })
        .await?;
    let b = run
        .step("b", || async {
            ran.set(ran.get() + 1);
            a * 2
        })
        .await?;
    run.step("c", || async {
        ran.set(ran.get() + 1);
        b + 3
    })
    .await
}

#[test]
fn recorded_steps_replay_without_running() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        let ran = Cell::new(0);
        let mut run = d.start(7, &10u64).await.unwrap();
        // Two steps, then the "crash": the run is dropped before step c.
        let n: u64 = run.input().unwrap();
        run.step("a", || async { n + 1 }).await.unwrap();
        run.step("b", || async { 22u64 }).await.unwrap();
        drop(run);

        let journal = MemoryJournal::with_entries(d.journal().entries());
        let d = Durable::new(journal);
        let mut runs = d.recover().await.unwrap();
        assert_eq!(runs.len(), 1);
        let mut run = runs.pop().unwrap();
        assert_eq!(run.id(), 7);
        assert!(run.replaying());
        let out = three_steps(&mut run, &ran).await.unwrap();
        assert_eq!(out, 25, "a and b come from the journal, c runs");
        assert_eq!(ran.get(), 1, "only step c ran");
        run.finish(out).await.unwrap();
        assert!(
            d.recover().await.unwrap().is_empty(),
            "finished workflows are not recovered"
        );
    });
}

#[test]
fn a_different_path_on_replay_is_refused() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        let mut run = d.start(1, &()).await.unwrap();
        run.step("charge", || async { 5u64 }).await.unwrap();
        drop(run);
        let d = Durable::new(MemoryJournal::with_entries(d.journal().entries()));
        let mut run = d.recover().await.unwrap().pop().unwrap();
        let err = run.step("refund", || async { 0u64 }).await.unwrap_err();
        assert_eq!(err.code(), Code::DurableDivergence);
        assert!(err.to_string().starts_with("GIONG-E0701"), "{err}");
    });
}

#[test]
fn a_changed_return_type_is_a_decode_error() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        let mut run = d.start(1, &()).await.unwrap();
        run.step("x", || async { 5u64 }).await.unwrap();
        drop(run);
        let d = Durable::new(MemoryJournal::with_entries(d.journal().entries()));
        let mut run = d.recover().await.unwrap().pop().unwrap();
        let err = run.step("x", || async { 0u32 }).await.unwrap_err();
        assert_eq!(err.code(), Code::DurableDecode);
    });
}

#[test]
fn a_deferred_start_is_written_before_the_first_plain_step_runs() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        let mut run = d.start_deferred(3, &1u64);
        assert!(d.journal().entries().is_empty());
        run.step("a", || async {
            assert_eq!(d.journal().entries().len(), 1, "the start is durable first");
            1u64
        })
        .await
        .unwrap();
        assert_eq!(d.journal().entries().len(), 2);
        run.finish(1u64).await.unwrap();
        assert!(d.recover().await.unwrap().is_empty());
        // No step at all: finish writes the start too.
        let run = d.start_deferred(4, &());
        run.finish(()).await.unwrap();
        assert_eq!(d.journal().entries().len(), 5);
        assert!(d.recover().await.unwrap().is_empty());
    });
}

#[test]
fn a_second_start_or_a_second_execution_is_refused() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        let mut a = d.start(1, &()).await.unwrap();
        let e = d.start(1, &()).await.err().unwrap();
        assert_eq!(e.code(), Code::DurableAlreadyStarted);
        // Two executions of the same workflow: the second to record a step loses.
        let mut b = d.recover().await.unwrap().pop().unwrap();
        a.step("x", || async { 1u64 }).await.unwrap();
        let e = b.step("x", || async { 2u64 }).await.unwrap_err();
        assert_eq!(e.code(), Code::DurableConflict);
    });
}

#[test]
fn compaction_keeps_start_and_finish_and_forgetting_frees_the_id() {
    use std::time::Duration;
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        let mut run = d.start(1, &()).await.unwrap();
        run.step("a", || async { 1u64 }).await.unwrap();
        run.step("b", || async { 2u64 }).await.unwrap();
        run.finish(7u64).await.unwrap();
        let mut open = d.start(2, &()).await.unwrap();
        open.step("a", || async { 1u64 }).await.unwrap();
        assert_eq!(d.output::<u64>(1).await.unwrap(), Some(7));
        assert_eq!(d.output::<u64>(2).await.unwrap(), None);
        // Too recent: nothing goes.
        assert_eq!(
            d.journal().compact(Duration::from_secs(60)).await.unwrap(),
            0
        );
        assert_eq!(d.journal().compact(Duration::ZERO).await.unwrap(), 2);
        assert_eq!(d.output::<u64>(1).await.unwrap(), Some(7));
        assert_eq!(
            d.start(1, &()).await.err().unwrap().code(),
            Code::DurableAlreadyStarted
        );
        assert_eq!(d.journal().forget(Duration::ZERO).await.unwrap(), 2);
        assert_eq!(d.output::<u64>(1).await.unwrap(), None);
        assert!(d.start(1, &()).await.is_ok(), "the id is free again");
        // The unfinished workflow kept everything.
        assert_eq!(
            d.journal()
                .entries()
                .iter()
                .filter(|e| e.workflow == 2)
                .count(),
            2
        );
    });
}

#[test]
fn a_version_point_keeps_old_workflows_on_their_path_and_new_ones_on_the_new_one() {
    giong::block_on(async {
        let d = Durable::new(MemoryJournal::default());
        // Old code: steps a, b and c, no version point. Crash after b.
        let mut old = d.start(1, &1u64).await.unwrap();
        old.step("a", || async { 1u64 }).await.unwrap();
        old.step("b", || async { 2u64 }).await.unwrap();
        drop(old);
        // A workflow that new code starts.
        let mut fresh = d.start(2, &2u64).await.unwrap();
        // New code: a, then a version point, then b or the new step tax.
        async fn new_code(run: &mut Run<MemoryJournal>) -> Result<Vec<&'static str>, Error> {
            let mut path = vec![];
            run.step("a", || async { 1u64 }).await?;
            path.push("a");
            if run.version("tax", 1).await? >= 1 {
                run.step("tax", || async { 7u64 }).await?;
                path.push("tax");
            }
            run.step("b", || async { 2u64 }).await?;
            path.push("b");
            run.step("c", || async { 3u64 }).await?;
            path.push("c");
            Ok(path)
        }
        assert_eq!(new_code(&mut fresh).await.unwrap(), ["a", "tax", "b", "c"]);
        drop(fresh);

        let mut runs = d.recover().await.unwrap();
        let mut fresh = runs.pop().unwrap();
        let mut old = runs.pop().unwrap();
        assert_eq!((old.id(), fresh.id()), (1, 2));
        // The old workflow recorded b past the version point: it replays a
        // and b on the original path, then runs c live.
        assert_eq!(new_code(&mut old).await.unwrap(), ["a", "b", "c"]);
        // The new one replays all of it, version point included.
        assert_eq!(new_code(&mut fresh).await.unwrap(), ["a", "tax", "b", "c"]);
        assert!(!fresh.replaying());
        // A workflow that old code left before the version point takes the
        // new path: nothing it recorded says otherwise.
        let mut early = d.start(3, &3u64).await.unwrap();
        early.step("a", || async { 1u64 }).await.unwrap();
        drop(early);
        let mut early = take(d.recover().await.unwrap(), 3);
        assert_eq!(new_code(&mut early).await.unwrap(), ["a", "tax", "b", "c"]);
        // A later version at the same place still reads 1 for this workflow.
        drop(fresh);
        let mut fresh = take(d.recover().await.unwrap(), 2);
        fresh.step("a", || async { 1u64 }).await.unwrap();
        assert_eq!(fresh.version("tax", 2).await.unwrap(), 1);
    });
}

fn take(runs: Vec<Run<MemoryJournal>>, id: u64) -> Run<MemoryJournal> {
    runs.into_iter().find(|r| r.id() == id).unwrap()
}
