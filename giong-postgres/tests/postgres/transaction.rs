//! How a transaction starts: `BEGIN` travels with the first statement, and
//! nothing sent in a transaction runs when its `BEGIN` failed.
//!
//! The connections go through a proxy in this process, which writes down
//! what the client sends, can change `BEGIN`, or the start of a pool's reset,
//! into an error the real server reports, and can hold the server's answers
//! back.

use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::task::Poll;
use std::time::{Duration, SystemTime};

use giong::net::{TcpListener, TcpStream, UnixStream};
use giong::time::{sleep, timeout};
use giong_postgres::{types::ToSql, Answer, Client, Config, Error, ErrorKind, Pool, Tls};

use crate::server::Server;
use crate::{all, each_when_woken, run, start};

#[derive(Default)]
pub(crate) struct Wire {
    /// The tags of the client's messages after its login, a new entry each
    /// time it sends after the server did: one entry is one round trip.
    turns: RefCell<Vec<String>>,
    /// The server sent something since the client did.
    answered: Cell<bool>,
    /// Every `BEGIN` becomes `BEGIM`, a syntax error.
    break_begin: Cell<bool>,
    /// The next request that begins with `SET exit_on_error = on`, as a
    /// pool's reset of a session does, begins with an error instead.
    pub(crate) break_reset: Cell<bool>,
    /// The next request that goes ahead of such a reset has an error in its
    /// second statement, when an error ends the session.
    pub(crate) break_guard: Cell<bool>,
    /// The server's answers wait here in the proxy.
    hold: Cell<bool>,
    /// The server's errors grow to more than a client with a small
    /// `max_result_size` reads.
    large_errors: Cell<bool>,
}

impl Wire {
    /// The round trips since the last call.
    fn turns(&self) -> Vec<String> {
        self.answered.set(true);
        std::mem::take(&mut self.turns.borrow_mut())
    }

    /// Waits until the client has sent `tags` since the last call.
    async fn sent(&self, tags: &str) {
        until("the client's messages", || {
            self.turns.borrow().concat() == tags
        })
        .await;
        self.turns();
    }
}

/// Waits for `what` to happen.
async fn until(what: &str, mut happened: impl FnMut() -> bool) {
    for _ in 0..20_000 {
        if happened() {
            return;
        }
        sleep(Duration::from_millis(1)).await;
    }
    panic!("still waiting for {what}");
}

/// More than a client ever reads with a small `max_result_size`: up to 1 MiB
/// it reads whatever the limit is.
const LARGE: usize = 2 << 20;

/// A proxy in front of the server, and the configuration to connect through
/// it.
pub(crate) fn proxy(s: &Server) -> (Config, Rc<Wire>) {
    let wire = Rc::new(Wire::default());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let socket = s.socket_dir.join(format!(".s.PGSQL.{}", s.port));
    let w = wire.clone();
    giong::spawn(async move {
        while let Ok(client) = listener.accept().await {
            let client = Rc::new(client);
            let server = Rc::new(UnixStream::connect(&socket).await.unwrap());
            giong::spawn(answers(server.clone(), client.clone(), w.clone()));
            giong::spawn(requests(client, server, w.clone()));
        }
    });
    let config = Config::new()
        .host("127.0.0.1")
        .port(port)
        .user("postgres")
        .database("postgres")
        .tls(Tls::Disable);
    (config, wire)
}

/// Passes the client's messages on, whole ones.
async fn requests(client: Rc<TcpStream>, server: Rc<UnixStream>, wire: Rc<Wire>) {
    let mut pending = Vec::new();
    let mut login = true;
    loop {
        let (n, chunk) = client.read(vec![0; 65536]).await;
        let Ok(n @ 1..) = n else { break };
        pending.extend_from_slice(&chunk[..n]);
        let mut out = Vec::new();
        loop {
            // The first message, the login, has no tag.
            let tag = usize::from(!login);
            let Some(len) = pending.get(tag..tag + 4) else {
                break;
            };
            let len = tag + i32::from_be_bytes(len.try_into().unwrap()) as usize;
            if pending.len() < len {
                break;
            }
            let mut message: Vec<u8> = pending.drain(..len).collect();
            if !login {
                if wire.break_begin.get() {
                    if let Some(at) = message.windows(6).position(|w| w == b"BEGIN\0") {
                        message[at + 4] = b'M';
                    }
                }
                let (reset, error) = (b"SET exit_on_error = on", b"SELECT 1 / 0          ");
                if message[5..].starts_with(reset) && wire.break_reset.take() {
                    message[5..][..error.len()].copy_from_slice(error);
                }
                let second = b"; SET SESSION AUTHORIZATION DEFAULT; RESET ALL\0";
                if message.ends_with(second) && wire.break_guard.take() {
                    let at = message.len() - second.len();
                    message[at..][..35].copy_from_slice(b"; SELECT 1 / 0                     ");
                }
                let mut turns = wire.turns.borrow_mut();
                if wire.answered.replace(false) || turns.is_empty() {
                    turns.push(String::new());
                }
                turns.last_mut().unwrap().push(message[0] as char);
            }
            login = false;
            out.extend(message);
        }
        if !out.is_empty() && server.write_all(out).await.0.is_err() {
            break;
        }
    }
    let _ = server.shutdown(std::net::Shutdown::Write);
}

/// Passes the server's answers back.
async fn answers(server: Rc<UnixStream>, client: Rc<TcpStream>, wire: Rc<Wire>) {
    let mut pending = Vec::new();
    loop {
        let (n, mut chunk) = server.read(vec![0; 65536]).await;
        let Ok(n @ 1..) = n else { break };
        chunk.truncate(n);
        while wire.hold.get() {
            sleep(Duration::from_millis(1)).await;
        }
        if wire.large_errors.get() {
            pending.extend_from_slice(&chunk);
            chunk.clear();
            while let Some(len) = pending.get(1..5) {
                let len = 1 + i32::from_be_bytes(len.try_into().unwrap()) as usize;
                if pending.len() < len {
                    break;
                }
                let message: Vec<u8> = pending.drain(..len).collect();
                if message[0] == b'E' {
                    chunk.push(b'E');
                    chunk.extend_from_slice(&(4 + LARGE as i32).to_be_bytes());
                    chunk.resize(chunk.len() + LARGE, b'x');
                } else {
                    chunk.extend(message);
                }
            }
        }
        wire.answered.set(true);
        if client.write_all(chunk).await.0.is_err() {
            break;
        }
    }
    let _ = client.shutdown(std::net::Shutdown::Write);
}

/// A connection through a proxy, another straight to the server, and an
/// empty table of one `int` column.
async fn setup(s: &Server, table: &str) -> (Client, Rc<Wire>, Client) {
    let (config, wire) = proxy(s);
    let client = Client::connect(&config).await.unwrap();
    let other = Client::connect(&s.local()).await.unwrap();
    other
        .batch_execute(&format!(
            "DROP TABLE IF EXISTS {table}; CREATE TABLE {table} (id int)"
        ))
        .await
        .unwrap();
    wire.turns();
    (client, wire, other)
}

async fn count(client: &Client, table: &str) -> i64 {
    let row = client
        .query_one(&format!("SELECT count(*) FROM {table}"), &[])
        .await
        .unwrap();
    row.get(0).unwrap()
}

/// Polls both futures in turn until both are done, as `join!` does.
async fn both<A, B>(a: impl Future<Output = A>, b: impl Future<Output = B>) -> (A, B) {
    let (mut a, mut b) = (pin!(a), pin!(b));
    let (mut one, mut two) = (None, None);
    poll_fn(|cx| {
        if one.is_none() {
            if let Poll::Ready(v) = a.as_mut().poll(cx) {
                one = Some(v);
            }
        }
        if two.is_none() {
            if let Poll::Ready(v) = b.as_mut().poll(cx) {
                two = Some(v);
            }
        }
        if one.is_some() && two.is_some() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    (one.unwrap(), two.unwrap())
}

/// The connection runs statements outside any transaction, and nothing is
/// left in flight.
async fn assert_usable(client: &mut Client, other: &Client, table: &str) {
    let e = client.batch_execute("SAVEPOINT s").await.unwrap_err();
    assert_eq!(e.server_code(), Some("25P01"), "no transaction open: {e}");
    assert_eq!(client.in_flight(), 0);
    let before = count(other, table).await;
    let insert = format!("INSERT INTO {table} VALUES (1)");
    let tx = client.transaction().await.unwrap();
    tx.execute(&insert, &[]).await.unwrap();
    assert_eq!(count(other, table).await, before, "not committed yet");
    tx.commit().await.unwrap();
    assert_eq!(count(other, table).await, before + 1);
    assert_eq!(client.in_flight(), 0);
}

#[test]
fn begin_travels_with_the_first_request() {
    run(|s| async move {
        let (mut client, wire, other) = setup(s, "tx_trips").await;
        let insert = "INSERT INTO tx_trips VALUES (1)";

        // The first time a statement runs: prepared behind BEGIN.
        let tx = client.transaction().await.unwrap();
        assert_eq!(tx.execute(insert, &[]).await.unwrap(), 1);
        tx.commit().await.unwrap();
        assert_eq!(wire.turns(), ["PBEPDS", "BES", "Q"]);
        assert_eq!(count(&other, "tx_trips").await, 1);

        // Prepared already: BEGIN, the statement and one Sync.
        let tx = client.transaction().await.unwrap();
        assert_eq!(tx.execute(insert, &[]).await.unwrap(), 1);
        assert_eq!(tx.execute(insert, &[]).await.unwrap(), 1);
        tx.commit().await.unwrap();
        assert_eq!(wire.turns(), ["PBEBES", "BES", "Q"]);
        assert_eq!(count(&other, "tx_trips").await, 3);

        // The whole transaction in one round trip.
        let tx = client.transaction().await.unwrap();
        assert_eq!(tx.commit_after(insert, &[]).await.unwrap(), 1);
        assert_eq!(wire.turns(), ["PBEBESQ"]);
        assert_eq!(count(&other, "tx_trips").await, 4);

        // Two at once go together.
        let tx = client.transaction().await.unwrap();
        let (a, b) = both(tx.execute(insert, &[]), tx.execute(insert, &[])).await;
        assert_eq!((a.unwrap(), b.unwrap()), (1, 1));
        tx.commit().await.unwrap();
        assert_eq!(wire.turns(), ["PBEBEHBES", "Q"]);
        assert_eq!(count(&other, "tx_trips").await, 6);

        // Two at once that are the same new statement: prepared once.
        let tx = client.transaction().await.unwrap();
        let new = "INSERT INTO tx_trips VALUES (2)";
        let (a, b) = both(tx.execute(new, &[]), tx.execute(new, &[])).await;
        assert_eq!((a.unwrap(), b.unwrap()), (1, 1));
        tx.commit().await.unwrap();
        assert_eq!(wire.turns().concat(), "PBEPDSBESBESQ");
        assert_eq!(count(&other, "tx_trips").await, 8);

        // Two different new statements: the second is not even prepared
        // before the answer to BEGIN.
        let tx = client.transaction().await.unwrap();
        let (a, b) = both(
            tx.query_one("SELECT 'one'", &[]),
            tx.query_one("SELECT 'two'", &[]),
        )
        .await;
        assert_eq!(a.unwrap().get::<String>(0).unwrap(), "one");
        assert_eq!(b.unwrap().get::<String>(0).unwrap(), "two");
        tx.commit().await.unwrap();
        let sent = wire.turns();
        assert_eq!(sent[0], "PBEPDS", "{sent:?}");
        assert_eq!(sent.concat().matches("PDS").count(), 2, "{sent:?}");

        // A simple query cannot share the Sync, so BEGIN gets its own.
        let tx = client.transaction().await.unwrap();
        tx.batch_execute(insert).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(wire.turns(), ["PBES", "Q", "Q"]);
        assert_eq!(count(&other, "tx_trips").await, 9);

        // Nothing sent at all.
        client.transaction().await.unwrap().commit().await.unwrap();
        assert_eq!(wire.turns(), ["PBES", "Q"]);
        client
            .transaction()
            .await
            .unwrap()
            .rollback()
            .await
            .unwrap();
        assert_eq!(wire.turns(), ["PBESQ"]);
        drop(client.transaction().await.unwrap());

        // One transaction right after another, on statements of every kind.
        for i in 0..40 {
            let tx = client.transaction().await.unwrap();
            if i % 4 != 0 {
                tx.execute(insert, &[]).await.unwrap();
            }
            if i % 2 == 0 {
                tx.commit().await.unwrap();
            }
        }
        assert_usable(&mut client, &other, "tx_trips").await;
        assert_eq!(count(&other, "tx_trips").await, 9 + 10 + 1);
    });
}

/// Statements sent at the same moment as the first one share its request,
/// and end as requests of their own would.
#[test]
fn statements_at_once_travel_with_begin_together() {
    run(|s| async move {
        let (mut client, wire, other) = setup(s, "tx_at_once").await;
        let index = "CREATE UNIQUE INDEX ON tx_at_once (id)";
        other.batch_execute(index).await.unwrap();
        let insert = "INSERT INTO tx_at_once VALUES ($1)";
        let ends = ["COMMIT", "END", "ABORT", "ROLLBACK"];
        let points = ["SAVEPOINT a", "ROLLBACK TO SAVEPOINT a"];
        for sql in [insert, ""].iter().chain(&points).chain(&ends) {
            client.batch_execute("BEGIN").await.unwrap();
            // Prepared, whether it works or not.
            let _ = client.execute(sql, &[]).await;
            client.batch_execute("ROLLBACK").await.unwrap();
        }
        wire.turns();

        // Each is answered when it is done, one without a statement too.
        let tx = client.transaction().await.unwrap();
        let n = all([
            tx.execute(insert, &[&1i32]),
            tx.execute("", &[]),
            tx.execute(insert, &[&2i32]),
        ])
        .await;
        assert_eq!(n.map(Result::unwrap), [1, 0, 1]);
        assert_eq!(tx.in_flight(), 0);
        assert_eq!(count(&other, "tx_at_once").await, 0);
        tx.commit().await.unwrap();
        assert_eq!(wire.turns(), ["PBEBEHBEHBES", "Q"]);
        assert_eq!(count(&other, "tx_at_once").await, 2);

        // One fails: those before it have run, those after it are refused.
        let tx = client.transaction().await.unwrap();
        let results = all([
            tx.execute("", &[]),
            tx.execute(insert, &[&1i32]),
            tx.execute(insert, &[&3i32]),
            tx.execute(insert, &[&4i32]),
        ])
        .await;
        let codes = results
            .each_ref()
            .map(|r| r.as_ref().map_err(|e| e.server_code()));
        let refused = Err(Some("25P02"));
        assert_eq!(codes, [Ok(&0), Err(Some("23505")), refused, refused]);
        // The server skipped them, and sent no error for them.
        for r in &results[2..] {
            assert!(matches!(r, Err(e) if e.db().is_none()), "{r:?}");
        }
        assert_eq!(wire.turns(), ["PBEBEHBEHBEHBES"]);
        assert_eq!(tx.in_flight(), 0);
        let e = tx.execute(insert, &[&5i32]).await.unwrap_err();
        assert_eq!(e.server_code(), Some("25P02"), "{e}");
        let e = tx.commit().await.unwrap_err();
        assert_eq!(e.server_code(), Some("25P02"), "{e}");
        assert_eq!(count(&other, "tx_at_once").await, 2);
        wire.turns();

        // What takes the transaction back to a savepoint is not skipped:
        // it goes in a request of its own, and what comes after it too.
        let tx = client.transaction().await.unwrap();
        let [a, b, c, d] = all([
            tx.execute("SAVEPOINT a", &[]),
            tx.execute(insert, &[&1i32]),
            tx.execute("ROLLBACK TO SAVEPOINT a", &[]),
            tx.execute(insert, &[&3i32]),
        ])
        .await;
        assert_eq!(b.unwrap_err().server_code(), Some("23505"));
        assert!(a.is_ok() && c.is_ok() && d.is_ok(), "{a:?} {c:?} {d:?}");
        tx.commit().await.unwrap();
        assert_eq!(wire.turns(), ["PBEBEHBES", "BESBES", "Q"]);
        assert_eq!(count(&other, "tx_at_once").await, 3);

        // Nor does anything join a first statement that ends the transaction
        // by hand. What comes after it is outside: each is kept once it has
        // its answer, whatever the next one does.
        for (sql, n) in ends.into_iter().zip(3..) {
            let tx = client.transaction().await.unwrap();
            let [end, kept, fails] = all([
                tx.execute(sql, &[]),
                tx.execute(insert, &[&(n * 10)]),
                tx.execute(insert, &[&1i32]),
            ])
            .await;
            assert_eq!((end.unwrap(), kept.unwrap()), (0, 1), "{sql}");
            assert_eq!(fails.unwrap_err().server_code(), Some("23505"), "{sql}");
            drop(tx);
            assert_eq!(count(&other, "tx_at_once").await, n as i64 + 1, "{sql}");
            assert_eq!(wire.turns()[0], "PBEBES", "{sql}");
        }

        // BEGIN fails: nothing of it runs.
        wire.break_begin.set(true);
        let tx = client.transaction().await.unwrap();
        let results = all([4, 5, 6].map(|id: i32| {
            let tx = &tx;
            async move { tx.execute(insert, &[&id]).await }
        }));
        for e in results.await.map(Result::unwrap_err) {
            assert_eq!(e.server_code(), Some("42601"), "{e}");
        }
        assert_eq!(wire.turns(), ["PBEBEHBEHBES"]);
        drop(tx);
        wire.break_begin.set(false);
        assert_eq!(count(&other, "tx_at_once").await, 7);
        other.batch_execute("TRUNCATE tx_at_once").await.unwrap();
        assert_usable(&mut client, &other, "tx_at_once").await;
    });
}

/// A statement that has to be prepared first is not overtaken by those behind
/// it that are prepared already, whoever is polled first once they are woken.
#[test]
fn statements_at_once_run_in_the_order_asked() {
    run(|s| async move {
        let (mut client, _wire, other) = setup(s, "tx_order").await;
        let log = "DROP TABLE IF EXISTS tx_log; CREATE TABLE tx_log (n serial, who int)";
        other.batch_execute(log).await.unwrap();
        let known = "INSERT INTO tx_log (who) VALUES ($1)";
        for (case, begun, woken) in [
            (1, true, false),
            (2, false, false),
            (3, true, true),
            (4, false, true),
        ] {
            client.execute(known, &[&0i32]).await.unwrap();
            other.batch_execute("TRUNCATE tx_log").await.unwrap();
            let new = |who| format!("INSERT INTO tx_log (who) VALUES ({who}) -- {case}");
            let (one, four, seven) = (new(1), new(4), new(7));
            let bad = format!("SELECT $1::int -- {case}");
            let tx = client.transaction().await.unwrap();
            if begun {
                tx.query_one("SELECT 1", &[]).await.unwrap();
            }
            type Statement<'a> = Pin<Box<dyn Future<Output = Result<(), Error>> + 'a>>;
            let statements: [Statement<'_>; 8] = [
                // Never sent once it is prepared: nothing is owed then.
                Box::pin(async { tx.execute(&bad, &[]).await.map(drop) }),
                Box::pin(async { tx.execute(&one, &[]).await.map(drop) }),
                Box::pin(async { tx.execute(known, &[&2i32]).await.map(drop) }),
                Box::pin(async { copied(&tx, 3).await }),
                Box::pin(async { tx.execute(&four, &[]).await.map(drop) }),
                Box::pin(async {
                    tx.batch_execute("INSERT INTO tx_log (who) VALUES (5)")
                        .await
                }),
                Box::pin(async { tx.execute(known, &[&6i32]).await.map(drop) }),
                Box::pin(async { tx.execute(&seven, &[]).await.map(drop) }),
            ];
            let results = match woken {
                true => each_when_woken(statements).await,
                false => all(statements).await,
            };
            for (at, result) in results.into_iter().enumerate() {
                assert_eq!(result.is_err(), at == 0, "case {case}, {at}: {result:?}");
            }
            tx.commit().await.unwrap();
            let rows = other.query("SELECT who FROM tx_log ORDER BY n", &[]).await;
            let who: Vec<i32> = rows.unwrap().iter().map(|r| r.get(0).unwrap()).collect();
            assert_eq!(who, [1, 2, 3, 4, 5, 6, 7], "case {case}");
        }
        assert_usable(&mut client, &other, "tx_order").await;
    });
}

/// Writes `who` to `tx_log`, with `copy_out` where there is one.
async fn copied(tx: &Client, who: i32) -> Result<(), Error> {
    let insert = format!("INSERT INTO tx_log (who) VALUES ({who})");
    #[cfg(feature = "copy")]
    {
        let sql = format!("COPY ({insert} RETURNING who) TO STDOUT");
        let mut copy = tx.copy_out(&sql).await?;
        while copy.chunk().await?.is_some() {}
        Ok(())
    }
    #[cfg(not(feature = "copy"))]
    tx.batch_execute(&insert).await
}

/// The statements and `COMMIT` in one round trip, `BEGIN` too if nothing ran
/// before, and each answer with its statement.
#[test]
fn commit_with_sends_its_statements_and_the_commit_together() {
    run(|s| async move {
        let (mut client, wire, other) = setup(s, "tx_with").await;
        let insert = "INSERT INTO tx_with VALUES ($1), ($2) RETURNING id";
        let update = "UPDATE tx_with SET id = id + 10 WHERE id = $1";
        let read = "SELECT id FROM tx_with ORDER BY id";
        let ids = |a: &Answer| -> Vec<i32> { a.rows().iter().map(|r| r.get(0).unwrap()).collect() };

        // The first time, each is prepared once those before it are sent, so
        // that one can use what another makes.
        let tx = client.transaction().await.unwrap();
        let [made, used, _, all] = tx
            .commit_with([
                ("CREATE TEMPORARY TABLE tx_with_new (id int)", &[]),
                ("INSERT INTO tx_with_new VALUES (7), (8)", &[]),
                (insert, &[&1i32, &2i32]),
                (read, &[]),
            ])
            .await
            .unwrap();
        assert_eq!((made.rows_affected(), used.rows_affected()), (0, 2));
        assert_eq!(ids(&all), [1, 2]);
        let tx = client.transaction().await.unwrap();
        tx.commit_with([(update, &[&0i32])]).await.unwrap();
        wire.turns();

        let tx = client.transaction().await.unwrap();
        let [new, moved, none, all] = tx
            .commit_with([
                (insert, &[&3i32, &4i32]),
                (update, &[&3i32]),
                (update, &[&99i32]),
                (read, &[]),
            ])
            .await
            .unwrap();
        assert_eq!(wire.turns(), ["PBEBEHBEHBEHBESQ"]);
        assert_eq!((ids(&new), new.rows_affected()), (vec![3, 4], 2));
        assert_eq!((ids(&moved), moved.rows_affected()), (vec![], 1));
        assert_eq!(none.rows_affected(), 0);
        assert_eq!((ids(&all), all.rows_affected()), (vec![1, 2, 4, 13], 4));
        assert_eq!(count(&other, "tx_with").await, 4);

        // After a statement; and nothing to run is a commit.
        for with in [true, false] {
            let tx = client.transaction().await.unwrap();
            tx.execute(update, &[&1i32]).await.unwrap();
            wire.turns();
            if with {
                let statements: [(&str, &[&dyn ToSql]); 2] =
                    [(update, &[&2i32]), (insert, &[&5i32, &6i32])];
                tx.commit_with(statements).await.unwrap();
                assert_eq!(wire.turns(), ["BESBESQ"]);
            } else {
                let [] = tx.commit_with([]).await.unwrap();
                assert_eq!(wire.turns(), ["Q"]);
            }
        }
        let tx = client.transaction().await.unwrap();
        let [] = tx.commit_with([]).await.unwrap();
        let rows = other.query(read, &[]).await.unwrap();
        let now: Vec<i32> = rows.iter().map(|r| r.get(0).unwrap()).collect();
        assert_eq!(now, [4, 5, 6, 11, 12, 13]);

        // More than go in one request with BEGIN, and without a cache.
        let tx = client.transaction().await.unwrap();
        tx.commit_with([(update, &[&0i32 as &dyn ToSql] as &[_]); 100])
            .await
            .unwrap();
        let config = s.local().statement_cache_capacity(0);
        let mut uncached = Client::connect(&config).await.unwrap();
        let tx = uncached.transaction().await.unwrap();
        let [new, _, all] = tx
            .commit_with([(insert, &[&7i32, &8i32]), (update, &[&7i32]), (read, &[])])
            .await
            .unwrap();
        assert_eq!(ids(&new), [7, 8]);
        assert_eq!(ids(&all), [4, 5, 6, 8, 11, 12, 13, 17]);
        assert_usable(&mut uncached, &other, "tx_with").await;
        assert_usable(&mut client, &other, "tx_with").await;
    });
}

/// Whatever fails, nothing of the transaction stays, and the error is that of
/// the first statement that failed.
#[test]
fn commit_with_keeps_nothing_when_one_fails() {
    run(|s| async move {
        let (mut client, wire, other) = setup(s, "tx_with_fails").await;
        let index = "ALTER TABLE tx_with_fails ADD UNIQUE (id) DEFERRABLE INITIALLY IMMEDIATE";
        other.batch_execute(index).await.unwrap();
        let insert = "INSERT INTO tx_with_fails VALUES ($1)";
        other.execute(insert, &[&1i32]).await.unwrap();
        let defer = "SET CONSTRAINTS ALL DEFERRED";
        let divide = "SELECT 1 / $1::int";
        type Params<'a> = &'a [&'a dyn ToSql];
        let bad: [(&str, Params<'_>); 2] = [(insert, &[&1i32]), (divide, &[&0i32])];
        let codes = ["23505", "22012"];
        // The first time round nothing is prepared.
        for known in [false, true] {
            for begun in [false, true] {
                for (sql, params) in bad {
                    for at in 0..3 {
                        let mut statements: [(&str, Params<'_>); 3] =
                            [(insert, &[&5i32]), (insert, &[&6i32]), (insert, &[&7i32])];
                        statements[at] = (sql, params);
                        let code = codes[usize::from(sql == divide)];
                        // What comes after the first to fail is not blamed.
                        if at == 0 {
                            statements[2] = bad[usize::from(sql != divide)];
                        }
                        let tx = client.transaction().await.unwrap();
                        if begun {
                            tx.execute(insert, &[&4i32]).await.unwrap();
                        }
                        let e = tx.commit_with(statements).await.unwrap_err();
                        let case = format!("{known} {begun} {sql} {at}: {e}");
                        assert_eq!(e.server_code(), Some(code), "{case}");
                        assert_eq!(count(&other, "tx_with_fails").await, 1, "{case}");
                    }
                }

                // One that cannot be sent: too few values, or no such table.
                for (sql, code) in [(insert, None), ("SELECT * FROM tx_no", Some("42P01"))] {
                    let tx = client.transaction().await.unwrap();
                    if begun {
                        tx.execute(insert, &[&4i32]).await.unwrap();
                    }
                    let e = tx
                        .commit_with([(insert, &[&5i32]), (sql, &[])])
                        .await
                        .unwrap_err();
                    assert_eq!(e.server_code(), code, "{e}");
                    // And behind one that fails at the server.
                    let tx = client.transaction().await.unwrap();
                    let e = tx
                        .commit_with([(insert, &[&1i32]), (sql, &[])])
                        .await
                        .unwrap_err();
                    assert_eq!(e.server_code(), Some("23505"), "{e}");
                    assert_eq!(count(&other, "tx_with_fails").await, 1);
                }
            }
        }

        // The COMMIT itself fails.
        let tx = client.transaction().await.unwrap();
        let e = tx
            .commit_with([(defer, &[]), (insert, &[&1i32])])
            .await
            .unwrap_err();
        assert_eq!(e.server_code(), Some("23505"), "{e}");

        // A statement before it failed.
        let tx = client.transaction().await.unwrap();
        assert!(tx.execute(divide, &[&0i32]).await.is_err());
        let e = tx.commit_with([(insert, &[&5i32])]).await.unwrap_err();
        assert_eq!(e.server_code(), Some("25P02"), "{e}");
        let tx = client.transaction().await.unwrap();
        assert!(tx.execute(divide, &[&0i32]).await.is_err());
        let e = tx.commit_with([]).await.unwrap_err();
        assert_eq!(e.server_code(), Some("25P02"), "{e}");
        assert_eq!(count(&other, "tx_with_fails").await, 1);

        // BEGIN failed: nothing runs, also of those that wait for its answer.
        wire.break_begin.set(true);
        for n in 0..3 {
            let tx = client.transaction().await.unwrap();
            let e = match n {
                0 => tx.commit_with([]).await.map(drop),
                1 => tx
                    .commit_with([(insert, &[&5i32]), (insert, &[&6i32])])
                    .await
                    .map(drop),
                _ => tx
                    .commit_with([(insert, &[&5i32 as &dyn ToSql] as &[_]); 100])
                    .await
                    .map(drop),
            };
            let e = e.unwrap_err();
            assert!(e.to_string().contains("BEGIN failed"), "{n}: {e}");
            assert_eq!(count(&other, "tx_with_fails").await, 1, "{n}");
        }
        wire.break_begin.set(false);
        other.batch_execute("TRUNCATE tx_with_fails").await.unwrap();
        assert_usable(&mut client, &other, "tx_with_fails").await;
    });
}

/// Given up before the `COMMIT` is sent, it leaves nothing; after, it may
/// have committed, all or nothing. The connection goes on either way.
#[test]
fn commit_with_given_up_is_all_or_nothing() {
    run(|s| async move {
        let (mut client, wire, other) = setup(s, "tx_with_dropped").await;
        let insert = "INSERT INTO tx_with_dropped VALUES ($1)";
        client.execute(insert, &[&1i32]).await.unwrap();
        other
            .batch_execute("TRUNCATE tx_with_dropped")
            .await
            .unwrap();
        wire.turns();

        // The second waits to be prepared: no COMMIT was sent.
        for begun in [true, false] {
            let new = format!("INSERT INTO tx_with_dropped VALUES (2) -- {begun}");
            let tx = client.transaction().await.unwrap();
            if begun {
                tx.query_one("SELECT 1", &[]).await.unwrap();
            }
            wire.hold.set(true);
            let mut commit = Box::pin(tx.commit_with([(insert, &[&1i32]), (&new, &[])]));
            start(&mut commit).await;
            until("the first statement", || {
                wire.turns.borrow().concat().ends_with("BES")
                    || wire.turns.borrow().concat().ends_with("PDS")
            })
            .await;
            drop(commit);
            wire.hold.set(false);
            client.query_one("SELECT 1", &[]).await.unwrap();
            assert_eq!(count(&other, "tx_with_dropped").await, 0, "{begun}");
            wire.turns();
        }

        wire.hold.set(true);
        let tx = client.transaction().await.unwrap();
        let mut commit = Box::pin(tx.commit_with([(insert, &[&1i32]), (insert, &[&2i32])]));
        start(&mut commit).await;
        wire.sent("PBEBEHBESQ").await;
        drop(commit);
        wire.hold.set(false);
        client.query_one("SELECT 1", &[]).await.unwrap();
        // Here it was sent, so here it has committed.
        assert_eq!(count(&other, "tx_with_dropped").await, 2);
        assert_usable(&mut client, &other, "tx_with_dropped").await;

        // A statement given up before it: no COMMIT is sent.
        let tx = client.transaction().await.unwrap();
        start(&mut Box::pin(tx.execute(insert, &[&9i32]))).await;
        let e = tx
            .commit_with([(insert, &[&9i32]), (insert, &[&9i32])])
            .await
            .unwrap_err();
        assert!(e.to_string().contains("given up"), "{e}");
        client.query_one("SELECT 1", &[]).await.unwrap();
        assert_eq!(count(&other, "tx_with_dropped").await, 3);
        assert_usable(&mut client, &other, "tx_with_dropped").await;
    });
}

/// A statement that nobody polls any more does not hold up those behind it,
/// and one given up while others wait for it lets them go.
#[test]
fn a_statement_left_alone_does_not_block_the_next() {
    run(|s| async move {
        let (mut client, _wire, other) = setup(s, "tx_left").await;
        let insert = "INSERT INTO tx_left VALUES ($1)";
        for begun in [true, false] {
            let new = format!("INSERT INTO tx_left VALUES (1) -- {begun}");
            let tx = client.transaction().await.unwrap();
            if begun {
                tx.query_one("SELECT 1", &[]).await.unwrap();
            }
            let mut left = Box::pin(tx.execute(&new, &[]));
            assert!(poll_fn(|cx| Poll::Ready(left.as_mut().poll(cx).is_pending())).await);
            // `left` only goes on below.
            assert_eq!(tx.execute(insert, &[&2i32]).await.unwrap(), 1);
            tx.batch_execute("SELECT 1").await.unwrap();
            assert_eq!(left.await.unwrap(), 1);
            tx.commit().await.unwrap();
        }
        assert_eq!(count(&other, "tx_left").await, 4);

        let tx = client.transaction().await.unwrap();
        tx.query_one("SELECT 1", &[]).await.unwrap();
        let new = "INSERT INTO tx_left VALUES (3) -- given up";
        let mut given_up = Some(Box::pin(tx.execute(new, &[])));
        let mut behind = Box::pin(tx.execute(insert, &[&4i32]));
        poll_fn(|cx| {
            let ahead = given_up.as_mut().unwrap().as_mut();
            assert!(ahead.poll(cx).is_pending());
            assert!(behind.as_mut().poll(cx).is_pending());
            given_up = None;
            Poll::Ready(())
        })
        .await;
        drop(given_up);
        let e = behind.await.unwrap_err();
        assert!(e.to_string().contains("given up"), "{e}");
        drop(tx);
        assert_eq!(count(&other, "tx_left").await, 4);
        assert_usable(&mut client, &other, "tx_left").await;
    });
}

/// The answer to one is not held back until the one after it is done.
#[test]
fn a_slow_statement_beside_the_first_does_not_hold_back_its_answer() {
    run(|s| async move {
        const LOCK: i64 = 7_216_001;
        let (mut client, wire, other) = setup(s, "tx_beside").await;
        let (fast, slow) = ("SELECT 1", "SELECT pg_advisory_xact_lock($1)");
        client.execute(fast, &[]).await.unwrap();
        client.execute(slow, &[&0i64]).await.unwrap();
        wire.turns();
        let sql = "SELECT pg_advisory_lock($1)";
        other.execute(sql, &[&LOCK]).await.unwrap();
        let tx = client.transaction().await.unwrap();
        let mut first = Box::pin(tx.execute(fast, &[]));
        let mut second = Box::pin(tx.execute(slow, &[&LOCK]));
        start(&mut first).await;
        start(&mut second).await;
        // Sent in one request, they are two that have no answer.
        assert_eq!(tx.in_flight(), 2);
        // The lock is let go of only once the first has its answer.
        assert_eq!(first.await.unwrap(), 1);
        start(&mut second).await;
        assert_eq!(tx.in_flight(), 1);
        let sql = "SELECT pg_advisory_unlock($1)";
        other.execute(sql, &[&LOCK]).await.unwrap();
        second.await.unwrap();
        assert_eq!(tx.in_flight(), 0);
        assert_eq!(wire.turns()[0], "PBEBEHBES");
        tx.commit().await.unwrap();
        assert_usable(&mut client, &other, "tx_beside").await;
    });
}

#[test]
fn a_statement_that_is_not_kept_travels_with_begin() {
    run(|s| async move {
        let (config, wire) = proxy(s);
        let mut client = Client::connect(&config.statement_cache_capacity(0))
            .await
            .unwrap();
        wire.turns();
        let tx = client.transaction().await.unwrap();
        let row = tx.query_one("SELECT 1 + 1", &[]).await.unwrap();
        assert_eq!(row.get::<i32>(0).unwrap(), 2);
        tx.commit().await.unwrap();
        assert_eq!(wire.turns().concat(), "PBEPDSBESCSQ");
    });
}

#[test]
fn a_value_that_does_not_convert_leaves_the_transaction_as_it_was() {
    run(|s| async move {
        let (mut client, wire, other) = setup(s, "tx_convert").await;
        let insert = "INSERT INTO tx_convert VALUES ($1)";
        client.execute(insert, &[&1i32]).await.unwrap();
        wire.turns();
        // Not sent, so the next statement is the first.
        let tx = client.transaction().await.unwrap();
        let e = tx.execute(insert, &[&true]).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Type, "{e}");
        tx.execute(insert, &[&2i32]).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(wire.turns(), ["PBEBES", "Q"]);
        assert_eq!(count(&other, "tx_convert").await, 2);
    });
}

/// `BEGIN` worked and the statement behind it did not, when it was parsed or
/// when it ran: the error is the statement's own, and the transaction cannot
/// be committed any more, as when `BEGIN` was waited for.
#[test]
fn a_first_statement_that_fails_aborts_the_transaction() {
    run(|s| async move {
        let (mut client, wire, other) = setup(s, "tx_first_fails").await;
        let insert = "INSERT INTO tx_first_fails VALUES (1)";
        client.query("SELECT 1 / $1::int4", &[&1i32]).await.unwrap();
        wire.turns();
        for (sql, params, code, sent) in [
            ("SELEKT 1", &[][..], "42601", "PBEPDS"),
            ("SELECT * FROM tx_no_such_table", &[], "42P01", "PBEPDS"),
            (
                "SELECT 1 / $1::int4",
                &[&0i32 as &dyn ToSql],
                "22012",
                "PBEBES",
            ),
        ] {
            let tx = client.transaction().await.unwrap();
            let e = tx.query(sql, params).await.unwrap_err();
            assert_eq!(e.server_code(), Some(code), "{sql}: {e}");
            assert!(!e.to_string().contains("BEGIN"), "{sql}: {e}");
            assert_eq!(wire.turns(), [sent], "{sql}");
            let e = tx.execute(insert, &[]).await.unwrap_err();
            assert_eq!(e.server_code(), Some("25P02"), "{sql}: {e}");
            let e = tx.commit().await.unwrap_err();
            assert_eq!(e.server_code(), Some("25P02"), "{sql}: {e}");
            assert_eq!(count(&other, "tx_first_fails").await, 0, "{sql}");
            assert_usable(&mut client, &other, "tx_first_fails").await;
            other
                .batch_execute("TRUNCATE tx_first_fails")
                .await
                .unwrap();
            wire.turns();
        }
    });
}

#[test]
fn nothing_runs_when_begin_fails() {
    run(|s| async move {
        let (mut client, wire, other) = setup(s, "tx_refused").await;
        let refused = |e: Error| {
            assert_eq!(e.server_code(), Some("42601"), "{e}");
            assert!(e.to_string().contains("BEGIN failed"), "{e}");
        };

        // The first statement is only bound behind BEGIN, and would commit if
        // it ran; or it is prepared there first.
        for (prepared, insert) in [
            (true, "INSERT INTO tx_refused VALUES (1)"),
            (false, "INSERT INTO tx_refused VALUES (2)"),
        ] {
            if prepared {
                client.execute(insert, &[]).await.unwrap();
                other.execute("DELETE FROM tx_refused", &[]).await.unwrap();
            }
            wire.break_begin.set(true);
            wire.turns();

            // One statement; the ones after it are not even sent.
            let tx = client.transaction().await.unwrap();
            refused(tx.execute(insert, &[]).await.unwrap_err());
            assert_eq!(count(&other, "tx_refused").await, 0);
            let sent = wire.turns();
            assert_eq!(sent, [if prepared { "PBEBES" } else { "PBEPDS" }]);
            refused(tx.execute(insert, &[]).await.unwrap_err());
            refused(tx.execute("SELECT 'new'", &[]).await.unwrap_err());
            refused(tx.batch_execute(insert).await.unwrap_err());
            refused(tx.commit().await.unwrap_err());
            wire.sent("Q").await; // The ROLLBACK.
            assert_eq!(count(&other, "tx_refused").await, 0);

            // Two at once.
            let tx = client.transaction().await.unwrap();
            let (a, b) = both(tx.execute(insert, &[]), tx.execute(insert, &[])).await;
            refused(a.unwrap_err());
            refused(b.unwrap_err());
            drop(tx);
            assert_eq!(count(&other, "tx_refused").await, 0);

            // A simple query first, and beside a statement.
            let tx = client.transaction().await.unwrap();
            refused(tx.batch_execute(insert).await.unwrap_err());
            drop(tx);
            let tx = client.transaction().await.unwrap();
            let (a, b) = both(tx.execute(insert, &[]), tx.batch_execute(insert)).await;
            refused(a.unwrap_err());
            refused(b.unwrap_err());
            tx.rollback().await.unwrap();
            assert_eq!(count(&other, "tx_refused").await, 0);

            // `commit_after`, whose COMMIT does not wait for BEGIN.
            let tx = client.transaction().await.unwrap();
            refused(tx.commit_after(insert, &[]).await.unwrap_err());
            assert_eq!(count(&other, "tx_refused").await, 0);

            // Nothing first: a commit is not a success.
            let tx = client.transaction().await.unwrap();
            refused(tx.commit().await.unwrap_err());

            #[cfg(feature = "copy")]
            {
                let mut tx = client.transaction().await.unwrap();
                let copy = "COPY tx_refused FROM STDIN";
                refused(tx.copy_in(copy).await.map(drop).unwrap_err());
                refused(tx.commit().await.unwrap_err());
                let tx = client.transaction().await.unwrap();
                let copy = "COPY tx_refused TO STDOUT";
                refused(tx.copy_out(copy).await.map(drop).unwrap_err());
            }
            #[cfg(feature = "stream")]
            {
                let mut tx = client.transaction().await.unwrap();
                let sql = "INSERT INTO tx_refused VALUES (1) RETURNING id";
                refused(tx.query_stream(sql, &[]).await.map(drop).unwrap_err());
            }

            // The error came while no statement was waiting.
            let tx = client.transaction().await.unwrap();
            until("the answer to BEGIN", || tx.in_flight() == 0).await;
            refused(tx.execute(insert, &[]).await.unwrap_err());
            drop(tx);

            wire.break_begin.set(false);
            assert_usable(&mut client, &other, "tx_refused").await;
            assert_eq!(count(&other, "tx_refused").await, 1);
            other.execute("DELETE FROM tx_refused", &[]).await.unwrap();
        }
    });
}

/// The client throws such an error away unread, so that all it sees of the
/// failed `BEGIN` is the `ReadyForQuery` of the statement behind it.
#[test]
fn nothing_runs_when_the_error_of_begin_is_too_large_to_read() {
    run(|s| async move {
        let (config, wire) = proxy(s);
        let mut client = Client::connect(&config.max_result_size(1024))
            .await
            .unwrap();
        let other = Client::connect(&s.local()).await.unwrap();
        other
            .batch_execute("DROP TABLE IF EXISTS tx_large; CREATE TABLE tx_large (id int)")
            .await
            .unwrap();
        let refused = |e: Error| {
            assert_eq!(e.kind(), ErrorKind::TooLarge, "{e}");
            assert!(e.to_string().contains("BEGIN failed"), "{e}");
        };
        let insert = "INSERT INTO tx_large VALUES (1)";
        for prepared in [false, true] {
            if prepared {
                client.execute(insert, &[]).await.unwrap();
                other.execute("DELETE FROM tx_large", &[]).await.unwrap();
            }
            wire.break_begin.set(true);
            wire.large_errors.set(true);

            // A statement right behind it, and one after the answer.
            let tx = client.transaction().await.unwrap();
            let first = timeout(Duration::from_secs(20), tx.execute(insert, &[])).await;
            refused(first.expect("the statement gets an answer").unwrap_err());
            refused(tx.execute(insert, &[]).await.unwrap_err());
            refused(tx.commit().await.unwrap_err());

            // Two at once.
            let tx = client.transaction().await.unwrap();
            let (a, b) = both(tx.execute(insert, &[]), tx.batch_execute(insert)).await;
            refused(a.unwrap_err());
            refused(b.unwrap_err());
            drop(tx);

            // Nothing behind it but the Sync of its own.
            let tx = client.transaction().await.unwrap();
            refused(tx.batch_execute(insert).await.unwrap_err());
            drop(tx);
            let tx = client.transaction().await.unwrap();
            refused(tx.commit().await.unwrap_err());

            wire.large_errors.set(false);
            wire.break_begin.set(false);
            assert_usable(&mut client, &other, "tx_large").await;
            assert_eq!(count(&other, "tx_large").await, 1, "prepared: {prepared}");
            other.execute("DELETE FROM tx_large", &[]).await.unwrap();
        }
    });
}

#[test]
fn a_transaction_starts_when_it_is_asked_for() {
    run(|s| async move {
        let (mut client, wire, other) = setup(s, "tx_now").await;
        client
            .batch_execute("SET application_name = 'giong-tx-now'")
            .await
            .unwrap();
        wire.turns();
        let clock = "SELECT clock_timestamp()";
        let tx = client.transaction().await.unwrap();
        // With no statement to carry it, BEGIN goes out on its own, and a
        // Sync after its answer: the server says the session is idle in the
        // transaction.
        until("BEGIN to end", || tx.in_flight() == 0).await;
        assert_eq!(wire.turns().concat(), "PBEHS");
        let state = other
            .query_one(
                "SELECT state FROM pg_stat_activity WHERE application_name = 'giong-tx-now'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(state.get::<&str>(0).unwrap(), "idle in transaction");
        let begun: SystemTime = other.query_one(clock, &[]).await.unwrap().get(0).unwrap();
        sleep(Duration::from_millis(200)).await;
        let row = tx
            .query_one("SELECT now(), clock_timestamp()", &[])
            .await
            .unwrap();
        let (now, statement) = (
            row.get::<SystemTime>(0).unwrap(),
            row.get::<SystemTime>(1).unwrap(),
        );
        assert!(now <= begun, "now() moved to the first statement");
        assert!(statement >= begun + Duration::from_millis(200));
        tx.commit().await.unwrap();
        assert_usable(&mut client, &other, "tx_now").await;
    });
}

#[test]
fn an_idle_transaction_is_ended_by_the_servers_timeout() {
    run(|s| async move {
        let (mut client, _, _) = setup(s, "tx_idle").await;
        client
            .batch_execute("SET idle_in_transaction_session_timeout = '50ms'")
            .await
            .unwrap();
        // No statement is ever sent in it.
        let tx = client.transaction().await.unwrap();
        until("the server to close the session", || tx.is_closed()).await;
        let e = tx.execute("SELECT 1", &[]).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Closed, "{e}");
        assert_eq!(e.server_code(), Some("25P03"), "{e}");
        assert_eq!(tx.commit().await.unwrap_err().kind(), ErrorKind::Closed);
    });
}

#[test]
fn a_connection_that_was_lost_fails_the_first_statement() {
    run(|s| async move {
        let (mut client, _, other) = setup(s, "tx_lost").await;
        let pid: i32 = client
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        // No task runs between these two: the client learns of the loss
        // only after it asked for the transaction.
        s.psql(&format!("SELECT pg_terminate_backend({pid}, 10000)"));
        let tx = client.transaction().await.unwrap();
        let e = tx
            .execute("INSERT INTO tx_lost VALUES (1)", &[])
            .await
            .unwrap_err();
        // The server's own words, as they were waiting in the socket.
        assert_eq!(e.server_code(), Some("57P01"), "{e}");
        assert!(e.is_transient(), "{e}");
        until("the connection to end", || tx.is_closed()).await;
        let e = tx.commit().await.unwrap_err();
        assert_eq!(e.server_code(), Some("57P01"), "{e}");
        let e = client.transaction().await.map(drop).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Closed, "{e}");
        assert_eq!(client.in_flight(), 0);
        assert_eq!(count(&other, "tx_lost").await, 0);
    });
}

#[test]
fn a_transaction_given_up_at_any_point_is_rolled_back() {
    run(|s| async move {
        let (mut client, wire, other) = setup(s, "tx_dropped").await;
        let insert = "INSERT INTO tx_dropped VALUES (2)";
        client.execute(insert, &[]).await.unwrap();
        other.execute("DELETE FROM tx_dropped", &[]).await.unwrap();
        wire.turns();

        // The future of `transaction()` never polled: nothing is sent.
        drop(client.transaction());
        client.batch_execute("SELECT 1").await.unwrap();
        assert_eq!(wire.turns(), ["Q"]);

        for at in 0..9 {
            for (broken, rollback) in [(false, false), (false, true), (true, false), (true, true)] {
                wire.break_begin.set(broken);
                let tx = client.transaction().await.unwrap();
                match at {
                    // BEGIN is not even written.
                    0 => {}
                    // Written, and not answered.
                    1 => {
                        wire.hold.set(true);
                        wire.sent("PBEH").await;
                    }
                    // Answered.
                    2 => until("the answer to BEGIN", || tx.in_flight() == 0).await,
                    // The first statement is given up before it is written.
                    3 => start(&mut Box::pin(tx.execute(insert, &[]))).await,
                    // Written, and not answered.
                    4 => {
                        wire.hold.set(true);
                        let mut first = Box::pin(tx.execute(insert, &[]));
                        start(&mut first).await;
                        wire.sent("PBEBES").await;
                    }
                    // A simple query is given up while it waits for BEGIN.
                    5 => start(&mut Box::pin(tx.batch_execute(insert))).await,
                    // A second statement is, and the first.
                    6 => {
                        let mut first = Box::pin(tx.execute(insert, &[]));
                        let mut second = Box::pin(tx.execute(insert, &[]));
                        start(&mut first).await;
                        start(&mut second).await;
                        drop(second);
                        assert_eq!(first.await.is_err(), broken);
                    }
                    // While it is prepared behind BEGIN.
                    7 => {
                        let new = format!("INSERT INTO tx_dropped VALUES ({broken}::int + 3)");
                        start(&mut Box::pin(tx.execute(&new, &[]))).await;
                    }
                    _ => assert_eq!(tx.execute(insert, &[]).await.is_err(), broken),
                }
                // From here to the ROLLBACK no other task runs.
                wire.hold.set(false);
                if rollback {
                    tx.rollback().await.unwrap();
                } else {
                    drop(tx);
                }
                wire.break_begin.set(false);
                assert_usable(&mut client, &other, "tx_dropped").await;
                let deleted = other.execute("DELETE FROM tx_dropped", &[]).await;
                assert_eq!(deleted.unwrap(), 1, "step {at}, {broken}, {rollback}");
                wire.turns();
            }
        }

        // A commit given up while it waits for BEGIN.
        wire.hold.set(true);
        let tx = client.transaction().await.unwrap();
        let mut commit = Box::pin(tx.commit());
        start(&mut commit).await;
        wire.sent("PBES").await;
        drop(commit);
        wire.hold.set(false);
        assert_usable(&mut client, &other, "tx_dropped").await;
        wire.turns();

        // The last statement and its COMMIT, given up on their way: they
        // may have run, and the connection goes on.
        wire.hold.set(true);
        let tx = client.transaction().await.unwrap();
        let mut commit = Box::pin(tx.commit_after(insert, &[]));
        start(&mut commit).await;
        wire.sent("PBEBESQ").await;
        drop(commit);
        // The next transaction begins before the last one's BEGIN is
        // answered: that answer is not its own.
        let tx = client.transaction().await.unwrap();
        wire.break_begin.set(true);
        wire.sent("PBEH").await;
        wire.hold.set(false);
        let e = tx.batch_execute(insert).await.unwrap_err();
        assert!(e.to_string().contains("BEGIN failed"), "{e}");
        drop(tx);
        wire.break_begin.set(false);
        assert_usable(&mut client, &other, "tx_dropped").await;
        assert_eq!(count(&other, "tx_dropped").await, 3);
    });
}

#[test]
fn a_first_statement_given_up_stops_the_commit() {
    run(|s| async move {
        let (mut client, _, other) = setup(s, "tx_first").await;
        let insert = "INSERT INTO tx_first VALUES (1)";
        client.execute(insert, &[]).await.unwrap();
        let tx = client.transaction().await.unwrap();
        // It is sent on the first poll, behind BEGIN.
        start(&mut Box::pin(tx.execute(insert, &[]))).await;
        let given_up = |e: Error| assert!(e.to_string().contains("given up"), "{e}");
        given_up(tx.execute(insert, &[]).await.unwrap_err());
        given_up(tx.batch_execute(insert).await.unwrap_err());
        // Nor once BEGIN and the statement are answered.
        until("the answers", || tx.in_flight() == 0).await;
        given_up(tx.execute(insert, &[]).await.unwrap_err());
        given_up(tx.commit().await.unwrap_err());
        let tx = client.transaction().await.unwrap();
        start(&mut Box::pin(tx.execute(insert, &[]))).await;
        given_up(tx.commit_after(insert, &[]).await.unwrap_err());
        client.batch_execute("SELECT 1").await.unwrap();
        assert_eq!(count(&other, "tx_first").await, 1);
        assert_usable(&mut client, &other, "tx_first").await;
    });
}

/// Whether a statement is sent at once depends on what the connection has
/// prepared and on how soon `BEGIN` is answered. That it was given up counts
/// all the same.
#[cfg(all(feature = "copy", feature = "stream"))]
#[test]
fn a_statement_given_up_before_it_is_sent_stops_the_commit() {
    run(|s| async move {
        let (mut client, wire, other) = setup(s, "tx_unsent").await;
        let insert = "INSERT INTO tx_unsent VALUES (1)";
        client.execute(insert, &[]).await.unwrap();
        let mut committed = Vec::new();
        for begun in [false, true] {
            for how in 0..6 {
                // Of a transaction that began, only what is prepared waits.
                if begun && how > 1 {
                    continue;
                }
                wire.hold.set(!begun);
                let mut tx = client.transaction().await.unwrap();
                if begun {
                    tx.execute(insert, &[]).await.unwrap();
                    wire.hold.set(true);
                }
                let new = format!("INSERT INTO tx_unsent SELECT {how} WHERE {begun}");
                match how {
                    0 => start(&mut Box::pin(tx.execute(&new, &[]))).await,
                    1 => start(&mut Box::pin(tx.query_stream(&new, &[]))).await,
                    2 => start(&mut Box::pin(tx.batch_execute(insert))).await,
                    3 => start(&mut Box::pin(tx.copy_in("COPY tx_unsent FROM STDIN"))).await,
                    4 => start(&mut Box::pin(tx.copy_out("COPY tx_unsent TO STDOUT"))).await,
                    // Behind one that is not given up.
                    _ => {
                        let mut first = Box::pin(tx.execute(insert, &[]));
                        start(&mut first).await;
                        start(&mut Box::pin(tx.execute(&new, &[]))).await;
                        wire.hold.set(false);
                        assert_eq!(first.await.unwrap(), 1);
                    }
                }
                wire.hold.set(false);
                match tx.commit().await {
                    Ok(()) => committed.push((begun, how)),
                    Err(e) => assert!(e.to_string().contains("given up"), "{e}"),
                }
            }
        }
        assert_eq!(committed, [], "(begun, how)");
        client.batch_execute("SELECT 1").await.unwrap();
        assert_eq!(count(&other, "tx_unsent").await, 1);

        // Given up outside a transaction, it is not one of the next's; and
        // one that fails before it is sent is not given up.
        start(&mut Box::pin(client.execute("SELECT 'new'", &[]))).await;
        let tx = client.transaction().await.unwrap();
        let e = tx.execute("SELECT $1::int", &[]).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Type, "{e}");
        tx.execute(insert, &[]).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(count(&other, "tx_unsent").await, 2);
        assert_usable(&mut client, &other, "tx_unsent").await;
    });
}

#[test]
fn a_stale_statement_behind_begin_is_not_run_again() {
    run(|s| async move {
        let (mut client, wire, other) = setup(s, "tx_stale").await;
        let sql = "SELECT * FROM tx_stale";
        client.query(sql, &[]).await.unwrap();
        other
            .batch_execute("ALTER TABLE tx_stale ADD COLUMN b int; INSERT INTO tx_stale VALUES (1)")
            .await
            .unwrap();
        wire.turns();
        // Its error aborts the transaction, so running it again would fail.
        let tx = client.transaction().await.unwrap();
        let e = tx.query(sql, &[]).await.unwrap_err();
        assert_eq!(e.server_code(), Some("0A000"), "{e}");
        assert_eq!(wire.turns(), ["PBEBES"]);
        let e = tx.commit().await.unwrap_err();
        assert_eq!(e.server_code(), Some("25P02"), "{e}");
        // Prepared again behind the next BEGIN.
        let tx = client.transaction().await.unwrap();
        assert_eq!(tx.query_one(sql, &[]).await.unwrap().len(), 2);
        tx.commit().await.unwrap();
        assert_eq!(count(&other, "tx_stale").await, 1);
    });
}

#[cfg(all(feature = "copy", feature = "stream"))]
#[test]
fn copies_and_streams_start_a_transaction() {
    run(|s| async move {
        let (mut client, wire, other) = setup(s, "tx_copy").await;
        let mut tx = client.transaction().await.unwrap();
        let mut copy = tx.copy_in("COPY tx_copy FROM STDIN").await.unwrap();
        copy.send(b"1\n2\n").await.unwrap();
        assert_eq!(copy.finish().await.unwrap(), 2);
        assert_eq!(count(&other, "tx_copy").await, 0);
        tx.commit().await.unwrap();
        assert_eq!(wire.turns().concat(), "PBESQdcQ");
        assert_eq!(count(&other, "tx_copy").await, 2);

        let tx = client.transaction().await.unwrap();
        let mut copy = tx.copy_out("COPY tx_copy TO STDOUT").await.unwrap();
        let mut data = Vec::new();
        while let Some(chunk) = copy.chunk().await.unwrap() {
            data.extend(chunk);
        }
        assert_eq!(data, b"1\n2\n");
        tx.commit().await.unwrap();
        assert_eq!(wire.turns(), ["PBES", "Q", "Q"]);

        let sql = "INSERT INTO tx_copy VALUES (3), (4) RETURNING id";
        for _ in 0..2 {
            let mut tx = client.transaction().await.unwrap();
            let mut rows = tx.query_stream(sql, &[]).await.unwrap();
            let mut ids = Vec::new();
            while let Some(row) = rows.next().await.unwrap() {
                ids.push(row.get::<i32>(0).unwrap());
            }
            drop(rows);
            assert_eq!(ids, [3, 4]);
            tx.commit().await.unwrap();
        }
        assert_eq!(wire.turns(), ["PBEPDS", "BES", "Q", "PBEBES", "Q"]);
        assert_eq!(count(&other, "tx_copy").await, 6);
        assert_usable(&mut client, &other, "tx_copy").await;
    });
}

#[test]
fn a_leaked_transaction_ends_when_its_connection_goes_back() {
    run(|s| async move {
        let (config, wire) = proxy(s);
        let pool = Pool::new(config, 1);
        pool.batch_execute("DROP TABLE IF EXISTS tx_leaked; CREATE TABLE tx_leaked (id int)")
            .await
            .unwrap();
        let insert = "INSERT INTO tx_leaked VALUES (1)";
        for broken in [false, true] {
            for at in 0..4 {
                let mut conn = pool.get().await.unwrap();
                wire.break_begin.set(broken);
                let tx = conn.transaction().await.unwrap();
                match at {
                    0 => {}
                    1 => until("the answer to BEGIN", || tx.in_flight() == 0).await,
                    2 => start(&mut Box::pin(tx.execute(insert, &[]))).await,
                    _ => assert_eq!(tx.execute(insert, &[]).await.is_err(), broken),
                }
                std::mem::forget(tx);
                drop(conn);
                // The next statement runs outside it, on the same
                // connection.
                let n = pool.query_one("SELECT count(*) FROM tx_leaked", &[]);
                let n: i64 = n.await.unwrap().get(0).unwrap();
                assert_eq!(n, 0, "step {at}, {broken}");
                wire.break_begin.set(false);
                let conn = pool.get().await.unwrap();
                let e = conn.batch_execute("SAVEPOINT s").await.unwrap_err();
                assert_eq!(e.server_code(), Some("25P01"), "{e}");
            }
        }
        assert_eq!(pool.stats().opened, 1);
    });
}

/// Without a pool nothing ends it on the server, but what the client knew of
/// it (refused, given up, not answered yet) is not said of the next one.
#[test]
fn a_transaction_after_a_leaked_one_is_its_own() {
    run(|s| async move {
        for broken in [false, true] {
            for at in 0..4 {
                let (mut client, wire, other) = setup(s, "tx_after_leak").await;
                wire.break_begin.set(broken);
                let tx = client.transaction().await.unwrap();
                let first = "INSERT INTO tx_after_leak VALUES (1)";
                match at {
                    0 => {}
                    1 => until("the answer to BEGIN", || tx.in_flight() == 0).await,
                    2 => start(&mut Box::pin(tx.execute(first, &[]))).await,
                    _ => assert_eq!(tx.execute(first, &[]).await.is_err(), broken),
                }
                // Until then the proxy may still have to break its BEGIN.
                until("the answers", || at == 0 || tx.in_flight() == 0).await;
                std::mem::forget(tx);
                if at != 0 {
                    wire.break_begin.set(false);
                }

                let tx = client.transaction().await.unwrap();
                let second = tx.execute("INSERT INTO tx_after_leak VALUES (2)", &[]);
                let step = format!("step {at}, {broken}");
                if at == 0 && broken {
                    // Both were refused.
                    let e = second.await.unwrap_err();
                    assert_eq!(e.server_code(), Some("42601"), "{step}: {e}");
                    drop(tx);
                    wire.break_begin.set(false);
                } else {
                    assert_eq!(second.await.unwrap(), 1, "{step}");
                    tx.commit().await.unwrap();
                    let sql = "SELECT count(*) FROM tx_after_leak WHERE id = 2";
                    let n: i64 = other.query_one(sql, &[]).await.unwrap().get(0).unwrap();
                    assert_eq!(n, 1, "{step}");
                }
                assert_usable(&mut client, &other, "tx_after_leak").await;
            }
        }
    });
}
