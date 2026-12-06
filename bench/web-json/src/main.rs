//! ns per operation, fastest of 7 rounds, the two libraries alternated.
use serde::{Deserialize, Serialize};
use std::hint::black_box;
use std::time::Instant;

#[derive(Serialize)]
struct Msg {
    message: &'static str,
}

#[derive(Serialize)]
struct User {
    id: u32,
    name: String,
    email: String,
    active: bool,
    score: f64,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct NewUser<'a> {
    #[serde(borrow)]
    name: std::borrow::Cow<'a, str>,
    email: String,
    age: u8,
    tags: Vec<String>,
    score: f64,
}

fn time(iters: u32, mut f: impl FnMut()) -> f64 {
    let t = Instant::now();
    for _ in 0..iters {
        f();
    }
    t.elapsed().as_secs_f64() * 1e9 / f64::from(iters)
}

fn row(name: &str, iters: u32, mut a: impl FnMut(), mut b: impl FnMut()) {
    let (mut sa, mut gb) = (f64::MAX, f64::MAX);
    for _ in 0..7 {
        sa = sa.min(time(iters, &mut a));
        gb = gb.min(time(iters, &mut b));
    }
    println!("{name}\t{sa:.1}\t{gb:.1}\t{:.2}", sa / gb);
}

fn main() {
    let users: Vec<User> = (0..100)
        .map(|i| User {
            id: i,
            name: format!("User {i}"),
            email: format!("user{i}@example.com"),
            active: i % 2 == 0,
            score: f64::from(i) * 1.5,
        })
        .collect();
    let body = br#"{"name":"Ada Lovelace","email":"ada@example.com","age":36,"tags":["math","engines","poetry"],"score":98.25}"#;
    println!("case\tserde_json_ns\tgiong_json_ns\tspeedup");
    row(
        "write /json",
        2_000_000,
        || {
            drop(black_box(
                serde_json::to_vec(black_box(&Msg {
                    message: "Hello, World!",
                }))
                .unwrap(),
            ))
        },
        || {
            drop(black_box(
                giong_json::serde::to_vec(black_box(&Msg {
                    message: "Hello, World!",
                }))
                .unwrap(),
            ))
        },
    );
    row(
        "write /users (100)",
        50_000,
        || drop(black_box(serde_json::to_vec(black_box(&users)).unwrap())),
        || {
            drop(black_box(
                giong_json::serde::to_vec(black_box(&users)).unwrap(),
            ))
        },
    );
    row(
        "read NewUser",
        1_000_000,
        || {
            drop(black_box(
                serde_json::from_slice::<NewUser>(black_box(body)).unwrap(),
            ))
        },
        || {
            drop(black_box(
                giong_json::serde::from_slice::<NewUser>(black_box(body)).unwrap(),
            ))
        },
    );
}
