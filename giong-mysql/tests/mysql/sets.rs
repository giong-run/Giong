//! Every result set of a statement: `query_sets`.

use giong_mysql::{Client, ErrorKind};

use crate::run;

async fn procedure(client: &Client, name: &str, body: &str) {
    client
        .batch_execute(&format!(
            "DROP PROCEDURE IF EXISTS {name}; CREATE PROCEDURE {name} {body}"
        ))
        .await
        .unwrap();
}

#[test]
fn a_procedure_gives_every_result_set_in_order() {
    run(|s| async move {
        let client = Client::connect(&s.local()).await.unwrap();
        client
            .batch_execute(
                "DROP TABLE IF EXISTS sets_log; CREATE TABLE sets_log (v INT); \
                 INSERT INTO sets_log VALUES (1), (2)",
            )
            .await
            .unwrap();
        procedure(
            &client,
            "sets_three",
            "(IN x INT) BEGIN \
               SELECT x AS first; \
               UPDATE sets_log SET v = v + 1; \
               SELECT v FROM sets_log WHERE v < 0; \
               SELECT x * 2 AS second, 'b' AS letter UNION ALL SELECT x * 3, 'c'; \
             END",
        )
        .await;
        for _ in 0..2 {
            let sets = client
                .query_sets("CALL sets_three(?)", &[&21])
                .await
                .unwrap();
            // The UPDATE gives no set; the empty SELECT keeps its place.
            assert_eq!(sets.len(), 3);
            assert_eq!(sets[0].len(), 1);
            assert_eq!(sets[0][0].columns()[0].name(), "first");
            assert_eq!(sets[0][0].get::<i64>("first").unwrap(), 21);
            assert!(sets[1].is_empty());
            assert_eq!(sets[2].len(), 2);
            assert_eq!(sets[2][0].columns().len(), 2);
            assert_eq!(sets[2][0].get::<i64>("second").unwrap(), 42);
            assert_eq!(sets[2][1].get::<i64>(0).unwrap(), 63);
            assert_eq!(sets[2][1].get::<&str>("letter").unwrap(), "c");
            // A column of another set is not in this row.
            assert!(sets[2][0].get::<i64>("first").is_err());
        }
        // query on the same statement still gives the first set only, with
        // its own columns.
        let rows = client.query("CALL sets_three(?)", &[&5]).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get::<i64>("first").unwrap(), 5);
        // The procedure ran each time.
        let row = client
            .query_one("SELECT MIN(v) FROM sets_log", &[])
            .await
            .unwrap();
        assert_eq!(row.get::<i64>(0).unwrap(), 4);
    });
}

#[test]
fn statements_other_than_procedures_give_one_set_or_none() {
    run(|s| async move {
        let client = Client::connect(&s.local()).await.unwrap();
        client
            .batch_execute("DROP TABLE IF EXISTS sets_plain; CREATE TABLE sets_plain (v INT)")
            .await
            .unwrap();
        let sets = client
            .query_sets("SELECT ? AS v UNION ALL SELECT 2", &[&1])
            .await
            .unwrap();
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[0].len(), 2);
        let sets = client
            .query_sets("SELECT v FROM sets_plain", &[])
            .await
            .unwrap();
        assert_eq!(sets.len(), 1);
        assert!(sets[0].is_empty());
        let sets = client
            .query_sets("INSERT INTO sets_plain VALUES (?)", &[&7])
            .await
            .unwrap();
        assert!(sets.is_empty());
        procedure(
            &client,
            "sets_writes",
            "() BEGIN UPDATE sets_plain SET v = 8; END",
        )
        .await;
        let sets = client.query_sets("CALL sets_writes()", &[]).await.unwrap();
        assert!(sets.is_empty());
        let row = client
            .query_one("SELECT v FROM sets_plain", &[])
            .await
            .unwrap();
        assert_eq!(row.get::<i64>(0).unwrap(), 8);
    });
}

#[test]
fn a_failing_statement_in_a_procedure_fails_the_call_and_the_connection_survives() {
    run(|s| async move {
        let client = Client::connect(&s.local()).await.unwrap();
        procedure(
            &client,
            "sets_fails",
            "() BEGIN SELECT 1 AS a; SELECT 2 AS b; SELECT * FROM sets_no_such_table; SELECT 3; END",
        )
        .await;
        let e = client
            .query_sets("CALL sets_fails()", &[])
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Db, "{e}");
        assert_eq!(e.server_code(), Some(1146), "{e}");
        let row = client.query_one("SELECT 'after'", &[]).await.unwrap();
        assert_eq!(row.get::<&str>(0).unwrap(), "after");
    });
}

#[test]
fn the_size_limit_bounds_all_the_sets_together() {
    run(|s| async move {
        let client = Client::connect(&s.local().max_result_size(10_000))
            .await
            .unwrap();
        // Each set alone fits in the limit; both together do not.
        let set = "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n \
                   WHERE i < 60) SELECT REPEAT('x', 100) FROM n";
        procedure(
            &client,
            "sets_large",
            &format!("() BEGIN {set}; {set}; END"),
        )
        .await;
        procedure(
            &client,
            "sets_one_large",
            &format!("() BEGIN {set}; SELECT 1; END"),
        )
        .await;
        let sets = client
            .query_sets("CALL sets_one_large()", &[])
            .await
            .unwrap();
        assert_eq!(sets[0].len(), 60);
        let e = client
            .query_sets("CALL sets_large()", &[])
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TooLarge, "{e}");
        assert!(e.to_string().contains("max_result_size"), "{e}");
        // A row larger than any message the client buffers, in a later set.
        procedure(
            &client,
            "sets_huge_row",
            "() BEGIN SELECT 1; SELECT REPEAT('x', 3000000); SELECT 2; END",
        )
        .await;
        let e = client
            .query_sets("CALL sets_huge_row()", &[])
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TooLarge, "{e}");
        let row = client.query_one("SELECT 5", &[]).await.unwrap();
        assert_eq!(row.get::<i64>(0).unwrap(), 5);
    });
}

#[test]
fn sets_in_a_transaction_and_a_dropped_call() {
    run(|s| async move {
        let mut client = Client::connect(&s.local()).await.unwrap();
        procedure(
            &client,
            "sets_slow",
            "() BEGIN SELECT 1 AS a; DO SLEEP(0.3); SELECT 2 AS b; END",
        )
        .await;
        // Given up half way: the rest is read and thrown away.
        let call = client.query_sets("CALL sets_slow()", &[]);
        let timed = giong::time::timeout(std::time::Duration::from_millis(100), call).await;
        assert!(timed.is_err(), "the call was still running");
        let row = client.query_one("SELECT 'after'", &[]).await.unwrap();
        assert_eq!(row.get::<&str>(0).unwrap(), "after");

        let tx = client.transaction().await.unwrap();
        let sets = tx.query_sets("CALL sets_slow()", &[]).await.unwrap();
        assert_eq!(sets.len(), 2);
        assert_eq!(sets[1][0].get::<i64>("b").unwrap(), 2);
        tx.commit().await.unwrap();
    });
}
