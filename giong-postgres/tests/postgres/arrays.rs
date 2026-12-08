//! Arrays: lists as parameters (`= ANY($1)`) and array columns read as
//! `Vec<T>`, for every element type this crate converts.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use giong_postgres::{Client, ErrorKind};

use crate::run;
use crate::server::Server;

async fn connect(s: &Server) -> Client {
    Client::connect(&s.local()).await.unwrap()
}

#[test]
fn a_list_goes_in_with_any() {
    run(|s| async move {
        let client = connect(s).await;
        client
            .batch_execute(
                "DROP TABLE IF EXISTS arr_any; CREATE TABLE arr_any (id int8, name text); \
                 INSERT INTO arr_any SELECT g, 'n' || g FROM generate_series(1, 10) g",
            )
            .await
            .unwrap();
        let ids = vec![2i64, 5, 7, 99];
        let rows = client
            .query(
                "SELECT name FROM arr_any WHERE id = ANY($1) ORDER BY id",
                &[&ids],
            )
            .await
            .unwrap();
        let names: Vec<&str> = rows.iter().map(|r| r.get(0).unwrap()).collect();
        assert_eq!(names, ["n2", "n5", "n7"]);

        let names = ["n1", "n3"];
        let n = client
            .execute("DELETE FROM arr_any WHERE name = ANY($1)", &[&names])
            .await
            .unwrap();
        assert_eq!(n, 2);

        // An empty list matches nothing.
        let none: &[i64] = &[];
        let rows = client
            .query("SELECT 1 FROM arr_any WHERE id = ANY($1)", &[&none])
            .await
            .unwrap();
        assert!(rows.is_empty());

        // `IN ($1)` takes one value: the error says what to write.
        let e = client
            .query("SELECT 1 FROM arr_any WHERE id IN ($1)", &[&ids])
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Type);
        assert!(e.to_string().contains("= ANY($1)"), "{e}");
    });
}

#[test]
fn arrays_round_trip_for_every_element_type() {
    run(|s| async move {
        let client = connect(s).await;
        let t = UNIX_EPOCH + Duration::from_micros(1_767_225_600_123_456);
        let before = UNIX_EPOCH - Duration::from_secs(86_400 * 365 * 40);
        let row = client
            .query_one(
                "SELECT $1::bool[], $2::int2[], $3::int4[], $4::int8[], $5::float4[], \
                 $6::float8[], $7::text[], $8::varchar[], $9::bytea[], $10::timestamptz[], \
                 $11::uuid[], $12::numeric[], $13::oid[], $14::jsonb[]",
                &[
                    &[true, false],
                    &vec![-7i16, i16::MAX],
                    &vec![Some(1i32), None, Some(i32::MIN)],
                    &vec![i64::MAX],
                    &vec![1.5f32, f32::INFINITY],
                    &vec![0.1f64, f64::NEG_INFINITY],
                    &vec![
                        "plain",
                        "with space",
                        "quote \" and \\",
                        "",
                        "NULL",
                        "{a,b}",
                    ],
                    &vec!["v".to_owned()],
                    &vec![vec![0u8, 1, 255], vec![]],
                    &vec![t, before],
                    &vec!["6c1b0a3e-0000-4000-8000-000000000000"],
                    &vec![0.25f64],
                    &vec![4_000_000_000i64],
                    &vec![r#"{"a": [1, "x"]}"#],
                ],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<Vec<bool>>(0).unwrap(), [true, false]);
        assert_eq!(row.get::<Vec<i16>>(1).unwrap(), [-7, i16::MAX]);
        assert_eq!(
            row.get::<Vec<Option<i32>>>(2).unwrap(),
            [Some(1), None, Some(i32::MIN)]
        );
        assert_eq!(row.get::<Vec<i64>>(3).unwrap(), [i64::MAX]);
        assert_eq!(row.get::<Vec<f32>>(4).unwrap(), [1.5, f32::INFINITY]);
        assert_eq!(row.get::<Vec<f64>>(5).unwrap(), [0.1, f64::NEG_INFINITY]);
        assert_eq!(
            row.get::<Vec<String>>(6).unwrap(),
            [
                "plain",
                "with space",
                "quote \" and \\",
                "",
                "NULL",
                "{a,b}"
            ]
        );
        assert_eq!(row.get::<Vec<String>>(7).unwrap(), ["v"]);
        assert_eq!(
            row.get::<Vec<Vec<u8>>>(8).unwrap(),
            [vec![0u8, 1, 255], vec![]]
        );
        assert_eq!(row.get::<Vec<SystemTime>>(9).unwrap(), [t, before]);
        assert_eq!(
            row.get::<Vec<String>>(10).unwrap(),
            ["6c1b0a3e-0000-4000-8000-000000000000"]
        );
        assert_eq!(row.get::<Vec<String>>(11).unwrap(), ["0.25"]);
        assert_eq!(row.get::<Vec<i64>>(12).unwrap(), [4_000_000_000]);
        assert_eq!(row.get::<Vec<String>>(13).unwrap(), [r#"{"a": [1, "x"]}"#]);
        assert_eq!(row.columns()[2].ty().to_string(), "integer[]");
    });
}

#[test]
fn timestamps_in_arrays_follow_the_session_time_zone() {
    run(|s| async move {
        let client = connect(s).await;
        client
            .batch_execute("SET TimeZone = 'Asia/Kolkata'")
            .await
            .unwrap();
        let t = UNIX_EPOCH + Duration::from_secs(1_767_225_600);
        let row = client
            .query_one("SELECT ARRAY[$1::timestamptz, NULL]", &[&t])
            .await
            .unwrap();
        assert_eq!(
            row.get::<Vec<Option<SystemTime>>>(0).unwrap(),
            [Some(t), None]
        );
        // Another date style is refused with what to do, never misread.
        client
            .batch_execute("SET DateStyle = 'SQL, DMY'")
            .await
            .unwrap();
        let e = client
            .query_one("SELECT ARRAY[$1::timestamptz]", &[&t])
            .await
            .unwrap()
            .get::<Vec<SystemTime>>(0)
            .unwrap_err();
        assert!(e.to_string().contains("DateStyle = ISO"), "{e}");
    });
}

#[test]
fn arrays_of_other_types_read_as_strings_and_go_in_as_literals() {
    run(|s| async move {
        let client = connect(s).await;
        client
            .batch_execute(
                "DROP TYPE IF EXISTS arr_mood CASCADE; \
                 CREATE TYPE arr_mood AS ENUM ('sad', 'ok', 'happy')",
            )
            .await
            .unwrap();
        let row = client
            .query_one(
                "SELECT $1::arr_mood[]",
                &[&vec![Some("ok"), None, Some("happy")]],
            )
            .await
            .unwrap();
        assert_eq!(
            row.get::<Vec<Option<String>>>(0).unwrap(),
            [Some("ok".to_owned()), None, Some("happy".to_owned())]
        );
        // `box[]` separates its elements with `;`.
        let row = client
            .query_one(
                "SELECT ARRAY[box '((0,0),(1,1))', box '((2,2),(3,3))']",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(
            row.get::<Vec<String>>(0).unwrap(),
            ["(1,1),(0,0)", "(3,3),(2,2)"]
        );
    });
}

#[test]
fn unreadable_arrays_fail_with_what_to_do() {
    run(|s| async move {
        let client = connect(s).await;
        let row = client
            .query_one(
                "SELECT ARRAY[[1,2],[3,4]], '[0:1]={5,6}'::int4[], ARRAY[1, NULL], 'x'::text",
                &[],
            )
            .await
            .unwrap();
        let e = row.get::<Vec<i32>>(0).unwrap_err();
        assert!(e.to_string().contains("more than one dimension"), "{e}");
        assert_eq!(row.get::<String>(0).unwrap(), "{{1,2},{3,4}}");
        assert_eq!(row.get::<Vec<i32>>(1).unwrap(), [5, 6]);
        let e = row.get::<Vec<i32>>(2).unwrap_err();
        assert!(e.to_string().contains("Option<i32>"), "{e}");
        let e = row.get::<i32>(2).unwrap_err();
        assert!(e.to_string().contains("Vec<i64>"), "{e}");
        let e = row.get::<Vec<String>>(3).unwrap_err();
        assert!(e.to_string().contains("not an array"), "{e}");
    });
}
