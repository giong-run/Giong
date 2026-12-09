//! `Client::query_stream` (the `stream` feature): rows as they arrive, with
//! bounded memory, errors in the middle, giving up, transactions.

use std::time::Duration;

use giong::time::sleep;
use giong_mysql::{Client, ErrorKind, Pool};

use crate::run;
use crate::server::Server;

/// A client whose recursive CTEs may count as far as the tests need.
async fn connect(s: &Server) -> Client {
    Client::connect(&s.deep_recursion(s.local())).await.unwrap()
}

/// `SELECT ... FROM n` over the numbers 1 to `count`, column `i`.
fn numbers(count: u64, select: &str) -> String {
    format!(
        "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count}) \
         SELECT {select} FROM n"
    )
}

/// The process's resident memory, in bytes, where `/proc` tells it (Linux).
fn resident() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096)
}

#[test]
fn a_result_larger_than_max_result_size_streams() {
    run(|s| async move {
        // 200 000 rows of about 100 bytes, 20 MiB: 20 times the limit.
        let mut client = Client::connect(&s.deep_recursion(s.local()).max_result_size(1 << 20))
            .await
            .unwrap();
        let sql = numbers(200_000, "i, REPEAT('x', 100)");
        let e = client.query(&sql, &[]).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TooLarge);

        let mut rows = client.query_stream(&sql, &[]).await.unwrap();
        assert_eq!(rows.columns().len(), 2);
        let mut n = 0i64;
        while let Some(row) = rows.next().await.unwrap() {
            n += 1;
            assert_eq!(row.get::<i64>(0).unwrap(), n);
        }
        assert_eq!(n, 200_000);
        assert_eq!(rows.rows_affected(), Some(200_000));
        assert!(rows.next().await.unwrap().is_none());
        drop(rows);
        let row = client.query_one("SELECT 7", &[]).await.unwrap();
        assert_eq!(row.get::<i64>(0).unwrap(), 7);
    });
}

#[test]
fn a_slow_reader_holds_the_server_back() {
    run(|s| async move {
        let mut client = connect(s).await;
        let token = client.cancel_token();
        // 2 GiB of rows.
        let mut rows = client
            .query_stream(&numbers(2_000_000, "i, REPEAT('y', 1000)"), &[])
            .await
            .unwrap();
        assert!(rows.next().await.unwrap().is_some());
        // The client stops reading once 256 KiB wait: the server fills the
        // socket and then waits to write. Without the pause the client
        // would take in hundreds of megabytes a second meanwhile.
        let before = resident();
        sleep(Duration::from_secs(2)).await;
        if let (Some(before), Some(after)) = (before, resident()) {
            let grown = after.saturating_sub(before);
            assert!(
                grown < 64 << 20,
                "the client took in {grown} bytes while paused"
            );
        }
        // It still reads on when asked.
        for _ in 0..10_000 {
            assert!(rows.next().await.unwrap().is_some());
        }
        // Given up: the rest is read and thrown away, and the connection
        // works again once the statement ends (cancelled here, to be quick).
        drop(rows);
        token.cancel().await.unwrap();
        let row = client.query_one("SELECT 8", &[]).await.unwrap();
        assert_eq!(row.get::<i64>(0).unwrap(), 8);
    });
}

#[test]
fn an_error_in_the_middle_comes_after_the_rows_before_it() {
    run(|s| async move {
        let mut client = connect(s).await;
        // A scalar subquery of two rows fails when it is evaluated.
        let mut rows = client
            .query_stream(
                &numbers(10_000, "IF(i = 5000, (SELECT 1 UNION SELECT 2), i)"),
                &[],
            )
            .await
            .unwrap();
        let mut n = 0;
        let e = loop {
            match rows.next().await {
                Ok(Some(_)) => n += 1,
                Ok(None) => panic!("the failing subquery was not reported"),
                Err(e) => break e,
            }
        };
        assert_eq!(n, 4999);
        assert_eq!(e.server_code(), Some(1242), "{e}");
        assert!(rows.next().await.unwrap().is_none());
        drop(rows);
        // A refused statement fails before any row.
        let e = client
            .query_stream("SELECT * FROM stream_no_such_table", &[])
            .await
            .unwrap_err();
        assert_eq!(e.server_code(), Some(1146));
        let e = client
            .query_stream("SELECT ?", &[&1, &2])
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Type, "{e}");
        assert_eq!(client.query_one("SELECT 1", &[]).await.unwrap().len(), 1);
    });
}

#[test]
fn a_row_larger_than_the_limit_fails_after_the_rows_before_it() {
    run(|s| async move {
        let mut client = Client::connect(&s.deep_recursion(s.local()).max_result_size(4096))
            .await
            .unwrap();
        let mut rows = client
            .query_stream(&numbers(100, "REPEAT('z', IF(i = 50, 10000, 10))"), &[])
            .await
            .unwrap();
        let mut n = 0;
        let e = loop {
            match rows.next().await {
                Ok(Some(_)) => n += 1,
                Ok(None) => panic!("the large row was not reported"),
                Err(e) => break e,
            }
        };
        assert_eq!(n, 49);
        assert_eq!(e.kind(), ErrorKind::TooLarge, "{e}");
        drop(rows);
        assert_eq!(client.query_one("SELECT 1", &[]).await.unwrap().len(), 1);
    });
}

#[test]
fn empty_results_writes_and_procedures_stream_too() {
    run(|s| async move {
        let mut client = connect(s).await;
        client
            .batch_execute(
                "DROP TABLE IF EXISTS stream_w; CREATE TABLE stream_w (id INT); \
                 INSERT INTO stream_w VALUES (1), (2), (3), (8), (9), (10); \
                 DROP PROCEDURE IF EXISTS stream_p; \
                 CREATE PROCEDURE stream_p() BEGIN SELECT id FROM stream_w; SELECT 'second'; END",
            )
            .await
            .unwrap();
        let mut rows = client
            .query_stream("SELECT id FROM stream_w WHERE id < 0", &[])
            .await
            .unwrap();
        assert_eq!(rows.columns()[0].name(), "id");
        assert!(rows.next().await.unwrap().is_none());
        assert_eq!(rows.rows_affected(), Some(0));
        drop(rows);
        let mut rows = client
            .query_stream("DELETE FROM stream_w WHERE id > ?", &[&7])
            .await
            .unwrap();
        assert!(rows.columns().is_empty());
        assert!(rows.next().await.unwrap().is_none());
        assert_eq!(rows.rows_affected(), Some(3));
        drop(rows);
        // A procedure streams its first set; the second is thrown away.
        let mut rows = client.query_stream("CALL stream_p()", &[]).await.unwrap();
        let mut ids = Vec::new();
        while let Some(row) = rows.next().await.unwrap() {
            ids.push(row.get::<i64>(0).unwrap());
        }
        ids.sort_unstable();
        assert_eq!(ids, [1, 2, 3]);
        drop(rows);
        let row = client.query_one("SELECT 'after'", &[]).await.unwrap();
        assert_eq!(row.get::<&str>(0).unwrap(), "after");
    });
}

#[test]
fn a_stream_given_up_in_a_transaction_stops_the_commit() {
    run(|s| async move {
        let mut client = connect(s).await;
        let mut tx = client.transaction().await.unwrap();
        let mut rows = tx.query_stream(&numbers(3, "i"), &[]).await.unwrap();
        let mut n = 0;
        while rows.next().await.unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 3);
        drop(rows);
        tx.commit().await.unwrap();

        // The first 100 rows come at once, then one every 50 ms.
        let mut tx = client.transaction().await.unwrap();
        let mut rows = tx
            .query_stream(
                &numbers(200, "IF(i > 100, SLEEP(0.05), 0), REPEAT('x', 1000)"),
                &[],
            )
            .await
            .unwrap();
        assert!(rows.next().await.unwrap().is_some());
        drop(rows);
        let e = tx.commit().await.unwrap_err();
        assert!(e.to_string().contains("given up"), "{e}");
    });
}

#[test]
fn a_pooled_connection_streams() {
    run(|s| async move {
        let pool = Pool::new(s.deep_recursion(s.local()), 2);
        let mut client = pool.get().await.unwrap();
        let mut rows = client.query_stream(&numbers(1000, "i"), &[]).await.unwrap();
        let mut n = 0;
        while rows.next().await.unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 1000);
        drop(rows);
        drop(client);
        assert_eq!(pool.query("SELECT 1", &[]).await.unwrap().len(), 1);
    });
}
