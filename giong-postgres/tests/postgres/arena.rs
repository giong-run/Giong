//! `query_in`: a result's rows in a `giong::arena::Arena` (the
//! `allocator-api` feature).

use std::time::Duration;

use giong::arena::Arena;
use giong::time::timeout;
use giong_postgres::{Client, ErrorKind, Pool};

use crate::run;

#[test]
fn query_in_reads_the_same_rows_as_query() {
    run(|s| async move {
        let client = Client::connect(&s.local()).await.unwrap();
        let sql = "SELECT n, 'row ' || n, CASE WHEN n % 3 = 0 THEN NULL ELSE n * 2 END \
                   FROM generate_series(1, $1::int4) AS n";
        let arena = Arena::new();
        let in_arena = client.query_in(sql, &[&500i32], &arena).await.unwrap();
        let plain = client.query(sql, &[&500i32]).await.unwrap();
        assert_eq!(in_arena.len(), 500);
        for (a, b) in in_arena.iter().zip(&plain) {
            assert_eq!(a.get::<i32>(0).unwrap(), b.get::<i32>(0).unwrap());
            assert_eq!(a.get::<&str>(1).unwrap(), b.get::<&str>(1).unwrap());
            assert_eq!(
                a.get::<Option<i32>>(2).unwrap(),
                b.get::<Option<i32>>(2).unwrap()
            );
            assert_eq!(format!("{a:?}"), format!("{b:?}"));
        }
        // 500 rows outgrow the first 4 KiB block.
        assert!(arena.allocated_bytes() > 4096, "{arena:?}");
    });
}

#[test]
fn rows_outlive_the_arena_variable() {
    run(|s| async move {
        let client = Client::connect(&s.local()).await.unwrap();
        let rows = {
            let arena = Arena::new();
            client
                .query_in("SELECT $1::text", &[&"kept"], &arena)
                .await
                .unwrap()
        };
        // The list holds a clone of the arena: its memory is still there.
        assert_eq!(rows[0].get::<&str>(0).unwrap(), "kept");
        let row = rows[0].clone();
        drop(rows);
        // A row shares its result's values (not the arena's list).
        assert_eq!(row.get::<&str>(0).unwrap(), "kept");
    });
}

#[test]
fn one_arena_serves_several_statements_and_errors_leave_it_usable() {
    run(|s| async move {
        let client = Client::connect(&s.local()).await.unwrap();
        let arena = Arena::new();
        let a = client
            .query_in("SELECT 1::int4", &[], &arena)
            .await
            .unwrap();
        let e = client
            .query_in("SELECT * FROM no_such_table", &[], &arena)
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Db);
        let b = client
            .query_in("SELECT 2::int4", &[], &arena)
            .await
            .unwrap();
        assert_eq!(a[0].get::<i32>(0).unwrap(), 1);
        assert_eq!(b[0].get::<i32>(0).unwrap(), 2);
        assert_eq!(arena.allocated_bytes(), 4096, "all in the first block");
    });
}

#[test]
fn a_result_over_the_limit_fails_in_an_arena_too() {
    run(|s| async move {
        let client = Client::connect(&s.local().max_result_size(10_000))
            .await
            .unwrap();
        let arena = Arena::new();
        let e = client
            .query_in(
                "SELECT repeat('x', 100) FROM generate_series(1, 1000)",
                &[],
                &arena,
            )
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TooLarge, "{e}");
        let ok = client
            .query_in("SELECT 'next'::text", &[], &arena)
            .await
            .unwrap();
        assert_eq!(ok[0].get::<&str>(0).unwrap(), "next");
    });
}

#[test]
fn a_dropped_query_in_leaves_the_connection_usable() {
    run(|s| async move {
        let client = Client::connect(&s.local()).await.unwrap();
        let arena = Arena::new();
        let gave_up = timeout(
            Duration::from_millis(50),
            client.query_in("SELECT pg_sleep(0.5), 1::int4", &[], &arena),
        )
        .await;
        assert!(gave_up.is_err(), "timed out");
        drop(arena);
        let arena = Arena::new();
        let rows = client
            .query_in("SELECT 3::int4", &[], &arena)
            .await
            .unwrap();
        assert_eq!(rows[0].get::<i32>(0).unwrap(), 3);
    });
}

#[test]
fn the_pool_takes_an_arena() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 2);
        let arena = Arena::new();
        let rows = pool
            .query_in("SELECT $1::int8 + 1", &[&41i64], &arena)
            .await
            .unwrap();
        assert_eq!(rows[0].get::<i64>(0).unwrap(), 42);
        // The same statements are refused as with `query`.
        let e = pool.query_in("BEGIN", &[], &arena).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Statement);
    });
}
