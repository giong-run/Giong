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
        // A rule names no link, and the directory is behind one on macOS.
        .files(elsewhere.path().canonicalize().unwrap(), Access::ReadOnly)
        .build()
        .unwrap();
    giong::spawn(grant.scope(|| work)).await.unwrap()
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

/// An engine is not opened over a pool that a grant keeps from its server,
/// and says that it was the grant. No server is needed for that.
#[cfg(feature = "postgres")]
#[test]
fn a_refusal_of_the_journals_pool_is_known_as_one() {
    use giong::grant::{is_refusal, Grant};
    use giong_durable::postgres::PgJournal;
    use giong_durable::Code;
    use giong_postgres::{Config, Pool};

    let nothing = Grant::builder("nothing").build().unwrap();
    let work = async {
        let config = Config::new().host("192.0.2.7").user("u");
        let journal = PgJournal::new(Pool::new(config, 1));
        Durable::builder(journal).open().await.map(drop)
    };
    let e = giong::block_on(nothing.scope(|| work)).unwrap_err();
    assert_eq!(e.code(), Code::DurableJournal, "{e}");
    assert!(is_refusal(&e), "{e}");
    assert!(is_refusal(&std::io::Error::from(e)));
}

/// A database of its own for the test `name`: its URL.
#[cfg(all(unix, feature = "postgres"))]
fn database(name: &str) -> Option<String> {
    use giong_durable::postgres::PgJournal;
    use giong_postgres::{Config, Pool};

    let pool = |url: &str| Pool::new(Config::from_url(url).unwrap(), 1);
    let server = common::pg::url("postgres")?;
    let name = format!("giong_context_{}_{name}", std::process::id());
    let create = format!("CREATE DATABASE {name}");
    giong::block_on(async { pool(&server).batch_execute(&create).await.unwrap() });
    let url = common::pg::url(&name)?;
    giong::block_on(async { PgJournal::migrate(&pool(&url)).await.unwrap() });
    Some(url)
}

/// A pool that an engine was given is a way to its server for all of the
/// engine's work, whatever the grant that it was opened under: also for the
/// connection that renews the lease while the steps hold all of the pool's.
#[cfg(all(unix, feature = "postgres"))]
#[test]
fn a_lease_is_renewed_under_the_grants_of_the_pool() {
    use giong_durable::postgres::PgJournal;
    use giong_durable::Failure;
    use giong_postgres::{Config, Pool};

    let Some(url) = database("lease") else {
        return;
    };
    let pool = || Pool::new(Config::from_url(&url).unwrap(), 1);
    giong::block_on(async {
        let (journal, look) = (pool(), pool());
        narrowly(async move {
            let until = async move || {
                let sql = "SELECT max(until) FROM giong_durable_workers";
                let row = look.query_one(sql, &[]).await?;
                row.get::<i64>(0)
            };
            let d = Durable::builder(PgJournal::new(journal))
                .workflow("w", async move |run: &mut Run<PgJournal>, _: ()| {
                    let step = async |tx: &giong_postgres::Transaction<'_>| {
                        // The transaction has the pool's one connection.
                        tx.execute("SELECT 1", &[]).await?;
                        let before = until().await?;
                        let started = std::time::Instant::now();
                        while until().await? == before {
                            assert!(started.elapsed() < Duration::from_secs(30), "never renewed");
                            giong::time::sleep(Duration::from_millis(20)).await;
                        }
                        Ok(())
                    };
                    run.tx_step("holds the pool", step)
                        .await
                        .map_err(Failure::from)
                })
                .lease(Duration::from_secs(3))
                .open()
                .await
                .unwrap();
            d.call::<_, ()>("w", 1, &()).await.unwrap();
        })
        .await;
    });
}

/// What a grant refuses it refuses again: the step fails at the first
/// attempt.
#[test]
fn a_step_that_a_grant_refuses_is_not_tried_again() {
    use giong_durable::{Code, MemoryJournal};
    use std::cell::Cell;
    use std::rc::Rc;

    giong::block_on(async {
        let tries = Rc::new(Cell::new(0));
        let tried = tries.clone();
        let d = Durable::builder(MemoryJournal::new())
            .workflow("w", async move |run: &mut Run<MemoryJournal>, _: ()| {
                let step = async |_: &str| {
                    tried.set(tried.get() + 1);
                    let grant = giong::grant::Grant::builder("nothing").build()?;
                    let listen = async { TcpListener::bind("127.0.0.1:0").map(drop) };
                    grant.scope(|| listen).await?;
                    Ok(())
                };
                Ok(run.step("s", step).await?)
            })
            .open()
            .await
            .unwrap();
        let e = d.call::<_, ()>("w", 1, &()).await.unwrap_err();
        assert_eq!(e.code(), Code::DurableWorkflowFailed);
        assert!(e.message().contains("GIONG-E0053"), "{e}");
        assert_eq!(tries.get(), 1);
    });
}

/// The same for a request, whose error is the client's.
#[cfg(feature = "http")]
#[test]
fn a_request_that_a_grant_refuses_is_not_sent_again() {
    use giong_durable::MemoryJournal;
    use std::cell::Cell;
    use std::rc::Rc;

    giong::block_on(async {
        let tries = Rc::new(Cell::new(0));
        let tried = tries.clone();
        let d = Durable::builder(MemoryJournal::new())
            .workflow("w", async move |run: &mut Run<MemoryJournal>, _: ()| {
                let client = giong_http::client::Client::new();
                let grant = giong::grant::Grant::builder("nothing").build()?;
                let send = run.http("h", &client, "POST", "http://192.0.2.7/", |r| {
                    tried.set(tried.get() + 1);
                    r
                });
                Ok(grant.scope(|| send).await.map(drop)?)
            })
            .open()
            .await
            .unwrap();
        let e = d.call::<_, ()>("w", 1, &()).await.unwrap_err();
        assert!(e.message().contains("GIONG-E0053"), "{e}");
        assert_eq!(tries.get(), 1);
    });
}

/// A waker that tries to listen when it is called: `Some` code of the
/// refusal, `None` if it had its way.
#[derive(Default)]
struct TriesOnWake(std::sync::Mutex<Vec<Option<giong::error::Code>>>);

impl std::task::Wake for TriesOnWake {
    fn wake(self: std::sync::Arc<Self>) {
        let got = TcpListener::bind("127.0.0.1:0").map_err(|e| giong::error::code(&e));
        self.0.lock().unwrap().push(got.err().flatten());
    }
}

/// Drives `work` under a grant that allows nothing, with a waker that is code
/// of that work: whoever wakes it, it is under the grant. `then` runs once
/// nothing has woken the work for a while.
async fn woken_under_a_grant<T>(
    work: impl std::future::Future<Output = T>,
    then: impl std::future::Future<Output = ()>,
) -> T {
    use std::task::{Context, Poll, Waker};

    let tries = std::sync::Arc::new(TriesOnWake::default());
    let waker = Waker::from(tries.clone());
    let nothing = giong::grant::Grant::builder("nothing").build().unwrap();
    let (mut work, mut then) = (std::pin::pin!(work), Some(then));
    let mut polls = 0;
    loop {
        let mut poll = || work.as_mut().poll(&mut Context::from_waker(&waker));
        let polled = nothing.scope(|| async { poll() }).await;
        let before = {
            let got = tries.0.lock().unwrap();
            let denied = Some(giong::error::Code::GrantDenied);
            assert!(got.iter().all(|g| *g == denied), "{got:?}");
            if let Poll::Ready(out) = polled {
                assert!(!got.is_empty(), "never woken");
                return out;
            }
            got.len()
        };
        polls += 1;
        if polls < 20 {
            // Polled again each time, as by a task that waits for more.
            giong::yield_now().await;
            continue;
        }
        let mut naps = 0;
        while tries.0.lock().unwrap().len() == before {
            giong::time::sleep(Duration::from_millis(5)).await;
            naps += 1;
            if naps == 40 {
                if let Some(then) = then.take() {
                    then.await;
                }
            }
            assert!(naps < 6000, "never woken");
        }
    }
}

/// A message is on its way to the disk: the flusher wakes its sender.
#[test]
fn the_flusher_wakes_a_sender_under_the_senders_grant() {
    let dir = tempfile::tempdir().unwrap();
    giong::block_on(async {
        let d = Durable::builder(FileJournal::open(dir.path().join("j")).unwrap())
            .workflow("w", async |run: &mut Run<FileJournal>, _: ()| {
                Ok(run.recv::<u64>("go", Duration::from_secs(60)).await?)
            })
            .open()
            .await
            .unwrap();
        d.start("w", 1, &()).await.unwrap();
        let send = d.send("w", 1, "go", &7u64);
        woken_under_a_grant(send, async {}).await.unwrap();
        assert_eq!(
            d.call::<_, Option<u64>>("w", 1, &()).await.unwrap(),
            Some(7)
        );
    });
}

/// A workflow that another engine runs ends: what its journal says of that
/// wakes the caller.
#[cfg(all(unix, feature = "postgres"))]
#[test]
fn news_of_anothers_workflow_wakes_its_caller_under_the_callers_grant() {
    use giong_durable::postgres::PgJournal;
    use giong_postgres::{Config, Pool};

    let Some(url) = database("news") else {
        return;
    };
    giong::block_on(async {
        let open = async || {
            let pool = Pool::new(Config::from_url(&url).unwrap(), 2);
            Durable::builder(PgJournal::new(pool))
                .workflow("w", async |run: &mut Run<PgJournal>, _: ()| {
                    Ok(run.recv::<u64>("go", Duration::from_secs(60)).await?)
                })
                .poll(Duration::from_secs(60))
                .open()
                .await
                .unwrap()
        };
        let (runs, asks) = (open().await, open().await);
        runs.start("w", 1, &()).await.unwrap();
        while runs.running() == 0 {
            giong::yield_now().await;
        }
        let send = async { runs.send("w", 1, "go", &7u64).await.unwrap() };
        let call = asks.call::<_, Option<u64>>("w", 1, &());
        let got = woken_under_a_grant(Box::pin(call), send).await;
        assert_eq!(got.unwrap(), Some(7));
        assert_eq!(asks.running(), 0);
    });
}

/// A caller waits under a grant for a workflow's end, which comes from
/// outside: the waker it was last polled with is code of the granted work.
#[test]
fn the_end_of_a_workflow_wakes_its_caller_under_the_callers_grant() {
    use giong_durable::MemoryJournal;

    giong::block_on(async {
        let d = Durable::builder(MemoryJournal::new())
            .workflow("w", async |run: &mut Run<MemoryJournal>, _: ()| {
                Ok(run.recv::<u64>("go", Duration::from_secs(60)).await?)
            })
            .open()
            .await
            .unwrap();
        let send = async { d.send("w", 1, "go", &7u64).await.unwrap() };
        let call = d.call::<_, Option<u64>>("w", 1, &());
        let got = woken_under_a_grant(call, send).await;
        assert_eq!(got.unwrap(), Some(7));
    });
}
