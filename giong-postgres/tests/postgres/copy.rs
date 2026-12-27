//! `COPY ... FROM STDIN` and `COPY ... TO STDOUT` (the `copy` feature):
//! `Client::copy_in`, `Client::copy_out`, `Transaction::copy_in`.
//!
//! Tests run at once against one server, so each uses tables of its own.

use std::future::{poll_fn, Future};
use std::pin::pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use giong::time::{sleep, timeout};
use giong_postgres::{Client, ErrorKind, Pool};

use crate::run;
use crate::server::Server;

/// Generous: the tests also run under valgrind and ThreadSanitizer.
const WAIT: Duration = Duration::from_secs(60);

async fn connect(s: &Server) -> Client {
    Client::connect(&s.local()).await.unwrap()
}

async fn table(client: &Client, name: &str, columns: &str) {
    client
        .batch_execute(&format!(
            "DROP TABLE IF EXISTS {name}; CREATE TABLE {name} ({columns})"
        ))
        .await
        .unwrap();
}

async fn count(client: &Client, table: &str) -> i64 {
    client
        .query_one(&format!("SELECT count(*) FROM {table}"), &[])
        .await
        .unwrap()
        .get(0)
        .unwrap()
}

/// `n` rows of text-format data, `id <tab> name <newline>`.
fn rows(n: u32) -> Vec<u8> {
    let mut data = Vec::new();
    for i in 0..n {
        data.extend_from_slice(format!("{i}\tname-{i}\n").as_bytes());
    }
    data
}

/// Waits until every task and operation but the caller's is gone.
async fn assert_no_leaks() {
    for _ in 0..500 {
        let s = giong::observe::worker_stats();
        if s.tasks == 0 && s.tracked_ops == 0 && s.free_recv_buffers == s.recv_buffers {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("leaked: {:?}", giong::observe::worker_stats());
}

#[test]
fn copy_in_loads_rows_split_anywhere() {
    run(|s| async move {
        let mut client = connect(s).await;
        table(&client, "copy_in_rows", "id int PRIMARY KEY, name text").await;
        let data = rows(50_000);
        let mut copy = client
            .copy_in("COPY copy_in_rows (id, name) FROM STDIN")
            .await
            .unwrap();
        assert!(!copy.is_binary());
        assert_eq!(copy.columns(), 2);
        // Pieces of every size, cutting rows and the buffer's edge anywhere.
        let mut rest = &data[..];
        let mut size = 1;
        while !rest.is_empty() {
            let (piece, tail) = rest.split_at(size.min(rest.len()));
            copy.send(piece).await.unwrap();
            rest = tail;
            size = size * 7 % 300_001 + 1;
        }
        assert_eq!(copy.finish().await.unwrap(), 50_000);
        assert_eq!(count(&client, "copy_in_rows").await, 50_000);
        let row = client
            .query_one("SELECT name FROM copy_in_rows WHERE id = 49999", &[])
            .await
            .unwrap();
        assert_eq!(row.get::<&str>(0).unwrap(), "name-49999");
        // CSV, in one large piece.
        table(&client, "copy_in_csv", "a int, b text").await;
        let mut csv = Vec::new();
        for i in 0..200_000 {
            csv.extend_from_slice(format!("{i},\"x,{i}\"\n").as_bytes());
        }
        let mut copy = client
            .copy_in("COPY copy_in_csv FROM STDIN WITH (FORMAT csv)")
            .await
            .unwrap();
        copy.send(&csv).await.unwrap();
        assert_eq!(copy.finish().await.unwrap(), 200_000);
        let b: String = client
            .query_one("SELECT b FROM copy_in_csv WHERE a = 7", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(b, "x,7");
    });
}

#[test]
fn copy_in_binary_format() {
    run(|s| async move {
        let mut client = connect(s).await;
        table(&client, "copy_in_binary", "a int4, b text").await;
        let mut data = b"PGCOPY\n\xff\r\n\0".to_vec();
        data.extend_from_slice(&0i32.to_be_bytes()); // flags
        data.extend_from_slice(&0i32.to_be_bytes()); // header extension
        for i in 0..3i32 {
            data.extend_from_slice(&2i16.to_be_bytes());
            data.extend_from_slice(&4i32.to_be_bytes());
            data.extend_from_slice(&i.to_be_bytes());
            data.extend_from_slice(&1i32.to_be_bytes());
            data.push(b'a' + i as u8);
        }
        data.extend_from_slice(&(-1i16).to_be_bytes());
        let mut copy = client
            .copy_in("COPY copy_in_binary FROM STDIN WITH (FORMAT binary)")
            .await
            .unwrap();
        assert!(copy.is_binary());
        copy.send(&data).await.unwrap();
        assert_eq!(copy.finish().await.unwrap(), 3);
        let b: String = client
            .query_one("SELECT b FROM copy_in_binary WHERE a = 2", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(b, "c");
    });
}

#[test]
fn a_bad_row_fails_the_copy_and_copies_nothing() {
    run(|s| async move {
        let mut client = connect(s).await;
        table(&client, "copy_in_bad", "id int").await;
        let mut copy = client.copy_in("COPY copy_in_bad FROM STDIN").await.unwrap();
        copy.send(b"1\n2\nthree\n4\n").await.unwrap();
        // The server may answer while data is still being sent, or at the
        // end: either way the error is the server's, and names the line.
        let e = match copy.send(&rows(20_000)).await {
            Err(e) => {
                drop(copy);
                e
            }
            Ok(()) => copy.finish().await.unwrap_err(),
        };
        assert_eq!(e.kind(), ErrorKind::Db, "{e}");
        assert_eq!(e.server_code(), Some("22P02"), "{e}");
        assert_eq!(count(&client, "copy_in_bad").await, 0);
        // The connection goes on.
        let mut copy = client.copy_in("COPY copy_in_bad FROM STDIN").await.unwrap();
        copy.send(b"5\n").await.unwrap();
        assert_eq!(copy.finish().await.unwrap(), 1);
    });
}

#[test]
fn a_bad_row_seen_while_sending_stops_send() {
    run(|s| async move {
        let mut client = connect(s).await;
        table(&client, "copy_in_bad_early", "id int").await;
        let mut copy = client
            .copy_in("COPY copy_in_bad_early FROM STDIN")
            .await
            .unwrap();
        copy.send(b"oops\n").await.unwrap();
        // Keep sending until the server's error comes back.
        let mut row = vec![b'1'; 1023];
        row.push(b'\n');
        let e = timeout(WAIT, async {
            loop {
                if let Err(e) = copy.send(&row).await {
                    break e;
                }
            }
        })
        .await
        .expect("the server's error stops send");
        assert_eq!(e.server_code(), Some("22P02"), "{e}");
        // Finishing returns the same error.
        assert_eq!(
            copy.finish().await.unwrap_err().server_code(),
            Some("22P02")
        );
        assert_eq!(
            client
                .query_one("SELECT 1", &[])
                .await
                .unwrap()
                .get::<i32>(0)
                .unwrap(),
            1
        );
    });
}

#[test]
fn dropping_copy_in_copies_nothing_and_keeps_the_connection() {
    run(|s| async move {
        let mut client = connect(s).await;
        table(&client, "copy_in_dropped", "id int").await;
        let mut copy = client
            .copy_in("COPY copy_in_dropped FROM STDIN")
            .await
            .unwrap();
        copy.send(&rows(10_000)).await.unwrap();
        drop(copy);
        assert_eq!(count(&client, "copy_in_dropped").await, 0);
        // A copy_in future dropped while it waits for the server.
        {
            let mut start = pin!(client.copy_in("COPY copy_in_dropped FROM STDIN"));
            poll_fn(|cx| {
                let _ = start.as_mut().poll(cx);
                Poll::Ready(())
            })
            .await;
        }
        assert_eq!(count(&client, "copy_in_dropped").await, 0);
        // A finish dropped once CopyDone is written still copies.
        let mut copy = client
            .copy_in("COPY copy_in_dropped FROM STDIN")
            .await
            .unwrap();
        copy.send(b"1\n2\n").await.unwrap();
        {
            let mut finish = pin!(copy.finish());
            poll_fn(|cx| {
                let _ = finish.as_mut().poll(cx);
                Poll::Ready(())
            })
            .await;
        }
        assert_eq!(count(&client, "copy_in_dropped").await, 2);
        drop(client);
        assert_no_leaks().await;
    });
}

#[test]
fn copy_sql_is_checked_before_anything_is_sent() {
    run(|s| async move {
        let mut client = connect(s).await;
        table(&client, "copy_checked", "id int").await;
        for sql in [
            "SELECT 1",
            "COPY copy_checked TO STDOUT",
            "COPY copy_checked FROM STDIN; DROP TABLE copy_checked",
            "INSERT INTO copy_checked VALUES (1)",
        ] {
            let e = client.copy_in(sql).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Statement, "{sql}: {e}");
        }
        for sql in [
            "COPY copy_checked FROM STDIN",
            "DELETE FROM copy_checked",
            "COPY copy_checked TO STDOUT; SELECT 1",
        ] {
            let e = client.copy_out(sql).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Statement, "{sql}: {e}");
        }
        assert_eq!(client.in_flight(), 0);
        // The server's refusal.
        let e = client
            .copy_in("COPY no_such_table FROM STDIN")
            .await
            .unwrap_err();
        assert_eq!(e.server_code(), Some("42P01"), "{e}");
        let e = client
            .copy_out("COPY no_such_table TO STDOUT")
            .await
            .unwrap_err();
        assert_eq!(e.server_code(), Some("42P01"), "{e}");
        assert_eq!(count(&client, "copy_checked").await, 0);
    });
}

#[test]
fn copy_out_streams_the_rows() {
    run(|s| async move {
        let mut client = connect(s).await;
        table(&client, "copy_out_rows", "id int, name text").await;
        let data = rows(100_000);
        let mut copy = client
            .copy_in("COPY copy_out_rows FROM STDIN")
            .await
            .unwrap();
        copy.send(&data).await.unwrap();
        copy.finish().await.unwrap();
        let mut out = client
            .copy_out("COPY (SELECT * FROM copy_out_rows ORDER BY id) TO STDOUT")
            .await
            .unwrap();
        assert!(!out.is_binary());
        assert_eq!(out.columns(), 2);
        let mut got = Vec::new();
        let mut chunks = 0;
        while let Some(chunk) = out.chunk().await.unwrap() {
            assert!(!chunk.is_empty());
            // The reader stops at 256 KiB and the row that crossed it.
            assert!(chunk.len() < 256 * 1024 + 64, "{}", chunk.len());
            got.extend_from_slice(&chunk);
            chunks += 1;
            // A slow reader: the server is held back, not buffered.
            if chunks % 4 == 0 {
                sleep(Duration::from_millis(1)).await;
            }
        }
        assert_eq!(got, data);
        assert_eq!(out.rows(), Some(100_000));
        assert_eq!(out.chunk().await.unwrap(), None);
        // CSV and binary.
        let mut out = client
            .copy_out("COPY (SELECT 1 AS a, 'x,y' AS b) TO STDOUT WITH (FORMAT csv, HEADER)")
            .await
            .unwrap();
        let mut csv = Vec::new();
        while let Some(chunk) = out.chunk().await.unwrap() {
            csv.extend_from_slice(&chunk);
        }
        assert_eq!(csv, b"a,b\n1,\"x,y\"\n");
        let mut out = client
            .copy_out("COPY (SELECT 7::int4) TO STDOUT WITH (FORMAT binary)")
            .await
            .unwrap();
        assert!(out.is_binary());
        let mut bin = Vec::new();
        while let Some(chunk) = out.chunk().await.unwrap() {
            bin.extend_from_slice(&chunk);
        }
        assert!(bin.starts_with(b"PGCOPY\n\xff\r\n\0"));
        assert!(bin.ends_with(&[0, 1, 0, 0, 0, 4, 0, 0, 0, 7, 0xff, 0xff]));
    });
}

#[test]
fn statements_pipelined_behind_copy_out_get_their_own_answers() {
    run(|s| async move {
        let client = Rc::new(connect(s).await);
        let mut out = client
            .copy_out("COPY (SELECT g FROM generate_series(1, 200000) g) TO STDOUT")
            .await
            .unwrap();
        // Sent while the copy streams; answered after it.
        let c = client.clone();
        let other = giong::spawn(async move {
            c.query_one("SELECT $1::int4 + 1", &[&41i32])
                .await
                .unwrap()
                .get::<i32>(0)
                .unwrap()
        });
        let mut lines = 0;
        while let Some(chunk) = out.chunk().await.unwrap() {
            lines += chunk.iter().filter(|&&b| b == b'\n').count();
        }
        assert_eq!(lines, 200_000);
        assert_eq!(timeout(WAIT, other).await.unwrap().unwrap(), 42);
    });
}

/// A `CopyOut` borrows nothing, so it can be dropped after its transaction,
/// in the middle of the next one: that one gave nothing up.
#[test]
fn a_copy_out_of_an_ended_transaction_does_not_stop_the_next() {
    run(|s| async move {
        let mut client = connect(s).await;
        client.execute("SELECT 2", &[]).await.unwrap();
        let sql = "COPY (SELECT repeat('x', 100) FROM generate_series(1, 100000)) TO STDOUT";
        let tx = client.transaction().await.unwrap();
        let mut old = tx.copy_out(sql).await.unwrap();
        assert!(old.chunk().await.unwrap().is_some());
        drop(tx);
        let tx = client.transaction().await.unwrap();
        drop(old);
        assert_eq!(tx.execute("SELECT 2", &[]).await.unwrap(), 1);
        // One of its own does stop it.
        drop(tx.copy_out(sql).await.unwrap());
        let e = tx.commit().await.unwrap_err();
        assert!(e.to_string().contains("given up"), "{e}");
    });
}

#[test]
fn dropping_copy_out_throws_the_rest_away() {
    run(|s| async move {
        let client = connect(s).await;
        let mut out = client
            .copy_out("COPY (SELECT repeat('x', 100) FROM generate_series(1, 100000)) TO STDOUT")
            .await
            .unwrap();
        assert!(out.chunk().await.unwrap().is_some());
        drop(out);
        let n: i32 = client
            .query_one("SELECT 5", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(n, 5);
        // Dropped before its first chunk, and before the server started it.
        drop(client.copy_out("COPY (SELECT 1) TO STDOUT").await.unwrap());
        {
            let mut start = pin!(client.copy_out("COPY (SELECT 1) TO STDOUT"));
            poll_fn(|cx| {
                let _ = start.as_mut().poll(cx);
                Poll::Ready(())
            })
            .await;
        }
        let n: i32 = client
            .query_one("SELECT 6", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(n, 6);
        drop(client);
        assert_no_leaks().await;
    });
}

#[test]
fn a_row_larger_than_the_limit_fails_copy_out() {
    run(|s| async move {
        let client = Client::connect(&s.local().max_result_size(1 << 20))
            .await
            .unwrap();
        let mut out = client
            .copy_out("COPY (SELECT repeat('x', 3 * 1024 * 1024)) TO STDOUT")
            .await
            .unwrap();
        let e = loop {
            match out.chunk().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("the copy ended without an error"),
                Err(e) => break e,
            }
        };
        assert_eq!(e.kind(), ErrorKind::TooLarge, "{e}");
        assert_eq!(out.chunk().await.unwrap(), None);
        // The whole output is larger than the limit, and that is fine.
        let mut out = client
            .copy_out("COPY (SELECT repeat('y', 1000) FROM generate_series(1, 5000)) TO STDOUT")
            .await
            .unwrap();
        let mut total = 0;
        while let Some(chunk) = out.chunk().await.unwrap() {
            total += chunk.len();
        }
        assert_eq!(total, 5000 * 1001);
    });
}

#[test]
fn copy_in_inside_a_transaction() {
    run(|s| async move {
        let mut client = connect(s).await;
        table(&client, "copy_in_tx", "id int").await;
        let mut tx = client.transaction().await.unwrap();
        tx.execute("INSERT INTO copy_in_tx VALUES (0)", &[])
            .await
            .unwrap();
        let mut copy = tx.copy_in("COPY copy_in_tx FROM STDIN").await.unwrap();
        copy.send(b"1\n2\n").await.unwrap();
        assert_eq!(copy.finish().await.unwrap(), 2);
        tx.commit().await.unwrap();
        assert_eq!(count(&client, "copy_in_tx").await, 3);
        // Rolled back with the transaction.
        let mut tx = client.transaction().await.unwrap();
        let mut copy = tx.copy_in("COPY copy_in_tx FROM STDIN").await.unwrap();
        copy.send(b"3\n").await.unwrap();
        copy.finish().await.unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(count(&client, "copy_in_tx").await, 3);
        // A copy dropped unfinished fails the transaction.
        let mut tx = client.transaction().await.unwrap();
        tx.execute("INSERT INTO copy_in_tx VALUES (9)", &[])
            .await
            .unwrap();
        let mut copy = tx.copy_in("COPY copy_in_tx FROM STDIN").await.unwrap();
        copy.send(b"4\n").await.unwrap();
        drop(copy);
        let e = tx.commit().await.unwrap_err();
        assert_eq!(e.server_code(), Some("25P02"), "{e}");
        assert_eq!(count(&client, "copy_in_tx").await, 3);
    });
}

#[test]
fn copy_through_a_pool() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 2);
        pool.batch_execute("DROP TABLE IF EXISTS copy_pool; CREATE TABLE copy_pool (id int)")
            .await
            .unwrap();
        // Not on the shared connections.
        let e = pool
            .batch_execute("COPY copy_pool FROM STDIN")
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Statement);
        assert!(e.to_string().contains("copy_in"), "{e}");
        // Copies given up go back to the pool cleanly.
        for _ in 0..3 {
            let mut conn = pool.get().await.unwrap();
            let mut copy = conn.copy_in("COPY copy_pool FROM STDIN").await.unwrap();
            copy.send(b"7\n8\n").await.unwrap();
            drop(copy);
        }
        {
            let mut conn = pool.get().await.unwrap();
            let mut copy = conn
                .copy_in("COPY copy_pool (id) FROM STDIN")
                .await
                .unwrap();
            copy.send(b"1\n2\n3\n").await.unwrap();
            assert_eq!(copy.finish().await.unwrap(), 3);
            let mut out = conn
                .copy_out("COPY (SELECT sum(id) FROM copy_pool) TO STDOUT")
                .await
                .unwrap();
            assert_eq!(out.chunk().await.unwrap().unwrap(), b"6\n");
        }
        // The shared connections run statements as before.
        let n: i64 = pool
            .query_one("SELECT count(*) FROM copy_pool", &[])
            .await
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(n, 3);
        // COPY TO STDOUT through query: refused output, a usable connection.
        let e = pool
            .execute("COPY copy_pool TO STDOUT", &[])
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Statement, "{e}");
        assert!(e.to_string().contains("copy_out"), "{e}");
        assert_eq!(
            pool.query_one("SELECT 1", &[])
                .await
                .unwrap()
                .get::<i32>(0)
                .unwrap(),
            1
        );
    });
}

#[test]
fn copy_in_waits_for_statements_in_flight() {
    run(|s| async move {
        let mut client = connect(s).await;
        table(&client, "copy_after", "id int").await;
        // A statement given up while it runs: its answer is still to come.
        {
            let mut q = pin!(client.query("SELECT pg_sleep(0.2)", &[]));
            poll_fn(|cx| {
                let _ = q.as_mut().poll(cx);
                Poll::Ready(())
            })
            .await;
        }
        assert_eq!(client.in_flight(), 1);
        let mut copy = client.copy_in("COPY copy_after FROM STDIN").await.unwrap();
        copy.send(b"1\n").await.unwrap();
        assert_eq!(copy.finish().await.unwrap(), 1);
    });
}

#[test]
fn a_cancelled_copy_fails_with_the_cancel() {
    run(|s| async move {
        let mut client = connect(s).await;
        table(&client, "copy_cancelled", "id int").await;
        let token = client.cancel_token();
        let mut copy = client
            .copy_in("COPY copy_cancelled FROM STDIN")
            .await
            .unwrap();
        copy.send(b"1\n").await.unwrap();
        token.cancel().await.unwrap();
        let e = timeout(WAIT, async {
            loop {
                if let Err(e) = copy.send(b"2\n").await {
                    break e;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the cancel ends the copy");
        assert_eq!(e.server_code(), Some("57014"), "{e}");
        drop(copy);
        assert_eq!(count(&client, "copy_cancelled").await, 0);
    });
}

#[test]
fn a_long_copy_is_bounded_by_the_statement_timeout() {
    run(|s| async move {
        // Made without the short timeout: on a slow disk the table alone can
        // take longer than that (issue #1262).
        table(&connect(s).await, "copy_timeout", "id int").await;
        let config = s.local().statement_timeout(Some(Duration::from_secs(1)));
        let mut client = Client::connect(&config).await.unwrap();
        let mut copy = client
            .copy_in("COPY copy_timeout FROM STDIN")
            .await
            .unwrap();
        let e = timeout(WAIT, async {
            loop {
                if let Err(e) = copy.send(b"1\n").await {
                    break e;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the statement timeout ends the copy");
        assert_eq!(e.server_code(), Some("57014"), "{e}");
    });
}
