//! `Client::query_stream` (the `stream` feature): rows as they arrive, with
//! bounded memory, errors in the middle, giving up, transactions.

use std::time::Duration;

use giong::time::sleep;
use giong_postgres::{Client, ErrorKind, Pool};

use crate::run;
use crate::server::Server;

async fn connect(s: &Server) -> Client {
    Client::connect(&s.local()).await.unwrap()
}

#[test]
fn a_result_larger_than_max_result_size_streams() {
    run(|s| async move {
        // 200 000 rows of about 100 bytes, 20 MiB: 20 times the limit.
        let mut client = Client::connect(&s.local().max_result_size(1 << 20))
            .await
            .unwrap();
        let sql = "SELECT g, repeat('x', 100) FROM generate_series(1, 200000) g";
        let e = client.query(sql, &[]).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TooLarge);

        let mut rows = client.query_stream(sql, &[]).await.unwrap();
        assert_eq!(rows.columns().len(), 2);
        let mut n = 0i32;
        while let Some(row) = rows.next().await.unwrap() {
            n += 1;
            assert_eq!(row.get::<i32>(0).unwrap(), n);
        }
        assert_eq!(n, 200_000);
        assert_eq!(rows.rows_affected(), Some(200_000));
        assert!(rows.next().await.unwrap().is_none());
        drop(rows);
        let row = client.query_one("SELECT 7", &[]).await.unwrap();
        assert_eq!(row.get::<i32>(0).unwrap(), 7);
    });
}

#[test]
fn a_slow_reader_holds_the_server_back() {
    run(|s| async move {
        let mut client = connect(s).await;
        let watcher = connect(s).await;
        let token = client.cancel_token();
        let mut rows = client
            .query_stream(
                "SELECT g, repeat('y', 1000) AS stream_backpressure FROM \
                 generate_series(1, 1000000) g",
                &[],
            )
            .await
            .unwrap();
        assert!(rows.next().await.unwrap().is_some());
        // The client stops reading once 256 KiB wait: the server fills the
        // socket and then waits to write. Without the pause it would send
        // the whole gigabyte meanwhile.
        let mut waited = false;
        for _ in 0..200 {
            let row = watcher
                .query_one(
                    "SELECT coalesce(wait_event, '') FROM pg_stat_activity \
                     WHERE query LIKE '%stream_backpressure%' AND pid <> pg_backend_pid()",
                    &[],
                )
                .await
                .unwrap();
            if row.get::<&str>(0).unwrap() == "ClientWrite" {
                waited = true;
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        assert!(waited, "the server never waited for the client to read");
        // Given up: the rest is read and thrown away, and the connection
        // works again once the statement ends (cancelled here, to be quick).
        drop(rows);
        token.cancel().await.unwrap();
        let row = client.query_one("SELECT 8", &[]).await.unwrap();
        assert_eq!(row.get::<i32>(0).unwrap(), 8);
    });
}

#[test]
fn an_error_in_the_middle_comes_after_the_rows_before_it() {
    run(|s| async move {
        let mut client = connect(s).await;
        let mut rows = client
            .query_stream(
                "SELECT 1 / (g - 5000) FROM generate_series(1, 10000) g",
                &[],
            )
            .await
            .unwrap();
        let mut n = 0;
        let e = loop {
            match rows.next().await {
                Ok(Some(_)) => n += 1,
                Ok(None) => panic!("the division by zero was not reported"),
                Err(e) => break e,
            }
        };
        assert_eq!(n, 4999);
        assert_eq!(e.server_code(), Some("22012"), "{e}");
        assert!(rows.next().await.unwrap().is_none());
        drop(rows);
        // A refused statement fails before any row.
        let e = client
            .query_stream("SELECT * FROM no_such_table", &[])
            .await
            .unwrap_err();
        assert_eq!(e.server_code(), Some("42P01"));
        let e = client
            .query_stream("SELECT $1::int4", &[&"not a number"])
            .await
            .unwrap_err();
        assert_eq!(e.server_code(), Some("22P02"));
        assert_eq!(client.query_one("SELECT 1", &[]).await.unwrap().len(), 1);
    });
}

#[test]
fn a_row_larger_than_the_limit_fails_after_the_rows_before_it() {
    run(|s| async move {
        let mut client = Client::connect(&s.local().max_result_size(4096))
            .await
            .unwrap();
        let mut rows = client
            .query_stream(
                "SELECT repeat('z', CASE WHEN g = 50 THEN 10000 ELSE 10 END) \
                 FROM generate_series(1, 100) g",
                &[],
            )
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
        assert_eq!(e.kind(), ErrorKind::TooLarge);
        drop(rows);
        assert_eq!(client.query_one("SELECT 1", &[]).await.unwrap().len(), 1);
    });
}

#[test]
fn empty_results_and_writes_stream_too() {
    run(|s| async move {
        let mut client = connect(s).await;
        client
            .batch_execute(
                "DROP TABLE IF EXISTS stream_w; CREATE TABLE stream_w (id int4); \
                 INSERT INTO stream_w SELECT generate_series(1, 10)",
            )
            .await
            .unwrap();
        let mut rows = client
            .query_stream("SELECT 1 WHERE false", &[])
            .await
            .unwrap();
        assert!(rows.next().await.unwrap().is_none());
        assert_eq!(rows.rows_affected(), Some(0));
        drop(rows);
        let mut rows = client
            .query_stream("DELETE FROM stream_w WHERE id > $1 RETURNING id", &[&7i32])
            .await
            .unwrap();
        let mut ids = Vec::new();
        while let Some(row) = rows.next().await.unwrap() {
            ids.push(row.get::<i32>(0).unwrap());
        }
        ids.sort_unstable();
        assert_eq!(ids, [8, 9, 10]);
        assert_eq!(rows.rows_affected(), Some(3));
    });
}

#[test]
fn a_stale_cached_statement_is_prepared_again() {
    run(|s| async move {
        let mut client = connect(s).await;
        client
            .batch_execute(
                "DROP TABLE IF EXISTS stream_stale; CREATE TABLE stream_stale (a int4); \
                 INSERT INTO stream_stale VALUES (1)",
            )
            .await
            .unwrap();
        let sql = "SELECT * FROM stream_stale";
        client.query(sql, &[]).await.unwrap();
        client
            .batch_execute("ALTER TABLE stream_stale ADD COLUMN b text DEFAULT 'b'")
            .await
            .unwrap();
        let mut rows = client.query_stream(sql, &[]).await.unwrap();
        let row = rows.next().await.unwrap().unwrap();
        assert_eq!(row.get::<&str>("b").unwrap(), "b");
    });
}

#[test]
fn a_stream_given_up_in_a_transaction_stops_the_commit() {
    run(|s| async move {
        let mut client = connect(s).await;
        let mut tx = client.transaction().await.unwrap();
        let mut rows = tx
            .query_stream("SELECT g FROM generate_series(1, 3) g", &[])
            .await
            .unwrap();
        let mut n = 0;
        while rows.next().await.unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 3);
        drop(rows);
        tx.commit().await.unwrap();

        // The server sends the first 100 rows at once (the rows fill its
        // output buffer), then takes 50 ms per row.
        let mut tx = client.transaction().await.unwrap();
        let mut rows = tx
            .query_stream(
                "SELECT CASE WHEN g > 100 THEN pg_sleep(0.05)::text END, repeat('x', 1000) \
                 FROM generate_series(1, 200) g",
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
        let pool = Pool::new(s.local(), 2);
        let mut client = pool.get().await.unwrap();
        let mut rows = client
            .query_stream("SELECT g FROM generate_series(1, 1000) g", &[])
            .await
            .unwrap();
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
