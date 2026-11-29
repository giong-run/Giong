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
        assert_eq!(err.code(), Code::Divergence);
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
        assert_eq!(err.code(), Code::Decode);
    });
}
