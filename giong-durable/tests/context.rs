//! Workflows, and the journal's own work (its commits, a log written anew,
//! the connections it opens), run in the context the engine was opened in,
//! not in that of the task that asks for a workflow: they go on after a
//! crash, when that task is gone, and a caller under a narrow capability
//! grant or with a full budget holds up and fails nobody else's records.

mod common;

use std::time::Duration;

use giong::budget::{self, Budget, Limits};
use giong::net::{TcpListener, TcpStream};
use giong_durable::file::FileJournal;
use giong_durable::{Durable, Journal, Run};

/// An engine whose workflow `w` takes `n` steps, each with a value of `bytes`
/// bytes, and returns the name of the budget it ran in.
async fn engine<J: Journal>(journal: J) -> Durable<J> {
    Durable::builder(journal)
        .workflow("w", async |run: &mut Run<J>, (n, bytes): (u32, u32)| {
            for _ in 0..n {
                run.step("s", async |_| Ok(vec![1u8; bytes as usize]))
                    .await?;
            }
            Ok(budget::current().map(|b| b.stats().name))
        })
        .open()
        .await
        .unwrap()
}

/// A connected pair; nothing is ever written to it.
async fn pair() -> (TcpStream, std::net::TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = std::net::TcpStream::connect(addr).unwrap();
    let stream = listener.accept().await.unwrap();
    (stream, peer)
}

#[test]
fn a_caller_in_a_full_budget_holds_up_no_other_and_pays_for_none() {
    let dir = tempfile::tempdir().unwrap();
    giong::block_on(async {
        let d = engine(FileJournal::open(dir.path().join("j")).unwrap()).await;
        // One I/O operation at once, taken by a read that nobody answers.
        let tenant = Budget::new("tenant", Limits::new().io(1));
        let (stream, _peer) = pair().await;
        let read = tenant
            .spawn(async move { stream.read(vec![0u8; 16]).await.0.map(|_| ()) })
            .await;
        for _ in 0..10 {
            giong::yield_now().await;
        }
        let before = tenant.stats();
        let call = |id: u32| {
            let d = d.clone();
            async move {
                d.call::<_, Option<String>>("w", id, &(20u32, 100u32))
                    .await
                    .unwrap()
            }
        };
        let theirs = tenant.spawn(call(1)).await;
        let others = giong::spawn(call(2));
        giong::time::timeout(Duration::from_secs(60), async {
            assert_eq!(others.await.unwrap(), None);
            assert_eq!(theirs.await.unwrap(), None, "ran in the caller's budget");
        })
        .await
        .expect("the journal waits for the tenant's I/O slot");
        let after = tenant.stats();
        assert_eq!(after.io.peak, before.io.peak, "I/O of the journal");
        assert_eq!(after.io.waited, 0, "I/O of the journal");
        assert_eq!(
            after.tasks.peak,
            before.tasks.used + 1,
            "the tenant's own tasks and no other"
        );
        read.abort();
    });
}

/// A journal that was opened before the runtime has its commits made by a task
/// that whoever writes first starts. A message is written in the task of
/// whoever sends it.
#[test]
fn a_sender_in_a_full_budget_holds_up_nobody_elses_records() {
    let dir = tempfile::tempdir().unwrap();
    let journal = FileJournal::open(dir.path().join("j")).unwrap();
    giong::block_on(async {
        let d = Durable::builder(journal)
            .workflow("w", async |run: &mut Run<_>, (): ()| {
                Ok(run.recv::<u32>("topic", Duration::from_secs(60)).await?)
            })
            .open()
            .await
            .unwrap();
        // One I/O operation at once, taken by a read that nobody answers.
        let tenant = Budget::new("tenant", Limits::new().io(1));
        let (stream, _peer) = pair().await;
        let read = tenant
            .spawn(async move { stream.read(vec![0u8; 16]).await.0.map(|_| ()) })
            .await;
        for id in 1..=2 {
            d.start("w", id, &()).await.unwrap();
        }
        // Both wait for their message, and nothing is left to write.
        giong::time::sleep(Duration::from_millis(100)).await;
        let send = |id: u32| {
            let d = d.clone();
            async move { d.send("w", id, "topic", &(10 * id)).await.unwrap() }
        };
        let theirs = tenant.spawn(send(1)).await;
        giong::time::timeout(Duration::from_secs(30), async {
            giong::spawn(send(2)).await.unwrap();
            let got = d.call::<_, Option<u32>>("w", 2, &()).await.unwrap();
            assert_eq!(got, Some(20));
            theirs.await.unwrap();
            let got = d.call::<_, Option<u32>>("w", 1, &()).await.unwrap();
            assert_eq!(got, Some(10));
        })
        .await
        .expect("the journal waits for the tenant's I/O slot");
        assert_eq!(tenant.stats().io.waited, 0, "I/O of the journal");
        read.abort();
    });
}

/// Runs `work` in a task that may only read an empty directory.
#[cfg(unix)]
async fn narrowly<T: 'static>(work: impl std::future::Future<Output = T> + 'static) -> T {
    use giong::grant::{Access, Grant};

    let elsewhere = tempfile::tempdir().unwrap();
    let grant = Grant::builder("narrow")
        .files(elsewhere.path(), Access::ReadOnly)
        .build()
        .unwrap();
    let task = giong::spawn(async move {
        giong::task::Scope::new()
            .grant(grant)
            .run(async { Ok::<_, std::io::Error>(work.await) })
            .await
    });
    task.await.unwrap().unwrap()
}

/// `giong::fs` does not check grants on Windows.
#[cfg(unix)]
#[test]
fn a_caller_under_a_narrow_grant_fails_no_rewrite_of_the_log() {
    const MIB: u32 = 1 << 20;
    let dir = tempfile::tempdir().unwrap();
    giong::block_on(async {
        let d = engine(FileJournal::open(dir.path().join("j")).unwrap()).await;
        // Once a workflow finished, nobody needs its steps: 60 MiB of them,
        // and the log is written anew on the way.
        let caller = d.clone();
        narrowly(async move {
            for id in 0..20 {
                let input = (3u32, MIB);
                let _: Option<String> = caller.call("w", id, &input).await.unwrap();
            }
        })
        .await;
        let forgotten = d.forget(Duration::ZERO).await;
        forgotten.expect("the journal's rewrite was refused");
        let size = d.journal().size().0;
        assert!(
            size < 40 * u64::from(MIB),
            "never written anew: {size} bytes"
        );
    });
}

#[cfg(all(unix, feature = "postgres"))]
#[test]
fn a_caller_under_a_narrow_grant_fails_no_connection_of_the_journal() {
    use giong_durable::postgres::PgJournal;
    use giong_postgres::{Config, Pool};

    let Some(url) = common::pg::url("postgres") else {
        return;
    };
    giong::block_on(async {
        let pool = || Pool::new(Config::from_url(&url).unwrap(), 1);
        let holder = pool();
        PgJournal::migrate(&holder).await.unwrap();
        let journal = pool();
        let d = engine(PgJournal::new(journal.clone())).await;
        // The one connection the pool had is gone: the next batch opens one.
        let pid: i32 = {
            let c = journal.get().await.unwrap();
            c.query_one("SELECT pg_backend_pid()", &[])
                .await
                .unwrap()
                .get(0)
                .unwrap()
        };
        holder
            .execute("SELECT pg_terminate_backend($1)", &[&pid])
            .await
            .unwrap();
        let call = |id: u32| {
            let d = d.clone();
            async move { d.call::<_, Option<String>>("w", id, &(3u32, 100u32)).await }
        };
        let narrow = giong::spawn(narrowly(call(1)));
        let other = giong::spawn(call(2));
        giong::time::timeout(Duration::from_secs(60), async {
            assert_eq!(narrow.await.unwrap().unwrap(), None);
            assert_eq!(other.await.unwrap().unwrap(), None);
        })
        .await
        .expect("the journal cannot connect");
    });
}
