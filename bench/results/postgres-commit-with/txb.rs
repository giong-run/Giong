//! txb <url> <shape> <variant> <tasks> <hot|own> <ms>; prints one csv line.
use futures::try_join;
use giong_postgres::{Client, Config, Error};
use std::{cell::RefCell, rc::Rc, time::{Duration, Instant}};

const LOCK: &str = "SELECT status FROM issues WHERE id = $1 FOR UPDATE";
const UPD: &str = "UPDATE issues SET status = $2::text, updated_at = now() WHERE id = $1";
const ACT: &str = "INSERT INTO activity (issue_id, user_id, old, new) VALUES ($1, $2, $3, $4)";
const INV: &str = "INSERT INTO invitations (team_id, email) VALUES ($1, $2) RETURNING id";
const NOTE: &str = "INSERT INTO notices (user_id, what) VALUES ($1, $2)";
const ONE: &str = "WITH old AS (SELECT status FROM issues WHERE id = $1 FOR UPDATE), \
 upd AS (UPDATE issues SET status = $2::text, updated_at = now() WHERE id = $1) \
 INSERT INTO activity (issue_id, user_id, old, new) SELECT $1, $3, status, $2::text FROM old";
const ONEINV: &str = "WITH n AS (INSERT INTO notices (user_id, what) VALUES ($3, $4)) \
 INSERT INTO invitations (team_id, email) VALUES ($1, $2) RETURNING id";

async fn go(c: &mut Client, shape: &str, v: &str, id: i64) -> Result<(), Error> {
    let (me, st) = (7i64, "done");
    if shape == "status" {
        if v == "sql" { c.execute(ONE, &[&id, &st, &me]).await?; return Ok(()); }
        let tx = c.transaction().await?;
        let row = tx.query_one(LOCK, &[&id]).await?;
        let old: &str = row.get(0)?;
        match v {
            "now" => { tx.execute(UPD, &[&id, &st]).await?; tx.execute(ACT, &[&id, &me, &old, &st]).await?; tx.commit().await?; }
            "rewrite" => { tx.execute(UPD, &[&id, &st]).await?; tx.commit_after(ACT, &[&id, &me, &old, &st]).await?; }
            _ => { let [_, _] = tx.commit_with([(UPD, &[&id, &st]), (ACT, &[&id, &me, &old, &st])]).await?; }
        }
    } else if shape == "invite" {
        let mail = "someone@example.com";
        if v == "sql" { c.query_one(ONEINV, &[&id, &mail, &me, &st]).await?; return Ok(()); }
        let tx = c.transaction().await?;
        match v {
            "now" => { tx.query_one(INV, &[&id, &mail]).await?; tx.execute(NOTE, &[&me, &st]).await?; tx.commit().await?; }
            "rewrite" => { tx.query_one(INV, &[&id, &mail]).await?; tx.commit_after(NOTE, &[&me, &st]).await?; }
            _ => { let [inv, _] = tx.commit_with([(INV, &[&id, &mail]), (NOTE, &[&me, &st])]).await?; let _: i64 = inv.rows()[0].get(0)?; }
        }
    } else {
        // hold: three reads behind a lock, then INSERT .. RETURNING (place a hold on an account)
        let tx = c.transaction().await?;
        const BAL: &str = "SELECT count(*) FROM invitations WHERE id = $1";
        const HELD: &str = "SELECT count(*) FROM notices WHERE id = $1";
        if v == "now" {
            tx.query_one(LOCK, &[&id]).await?; tx.query_one(BAL, &[&id]).await?; tx.query_one(HELD, &[&id]).await?;
            tx.query_one(INV, &[&id, &st]).await?; tx.commit().await?;
        } else {
            let (p1, p2, p3): ([&dyn giong_postgres::ToSql; 1], [&dyn giong_postgres::ToSql; 1], [&dyn giong_postgres::ToSql; 1]) = ([&id], [&id], [&id]);
            try_join!(tx.query_one(LOCK, &p1), tx.query_one(BAL, &p2), tx.query_one(HELD, &p3))?;
            if v == "rewrite" { tx.query_one(INV, &[&id, &st]).await?; tx.commit().await?; }
            else { let [h] = tx.commit_with([(INV, &[&id, &st])]).await?; let _: i64 = h.rows()[0].get(0)?; }
        }
    }
    Ok(())
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (shape, v, tasks, hot, ms) = (a[2].clone(), a[3].clone(), a[4].parse::<usize>().unwrap(), a[5] == "hot", a[6].parse::<u64>().unwrap());
    let cfg = Config::from_url(&a[1]).unwrap();
    giong::block_on(async move {
        let lat = Rc::new(RefCell::new(Vec::new()));
        let mut hs = Vec::new();
        let mut cs = Vec::new();
        for _ in 0..tasks { cs.push(Client::connect(&cfg).await.unwrap()); }
        for c in cs.iter_mut() { for _ in 0..2 { go(c, &shape, &v, 1).await.unwrap(); } }
        let t0 = Instant::now();
        let (warm, end) = (t0 + Duration::from_millis(200), t0 + Duration::from_millis(200 + ms));
        for (i, mut c) in cs.into_iter().enumerate() {
            let (lat, shape, v) = (lat.clone(), shape.clone(), v.clone());
            hs.push(giong::spawn(async move {
                let mut n = 0i64;
                loop {
                    let s = Instant::now();
                    if s >= end { break; }
                    n += 1;
                    let id = if hot { 1 } else { 1 + i as i64 * 1000 + n % 1000 };
                    go(&mut c, &shape, &v, id).await.unwrap();
                    if s >= warm { lat.borrow_mut().push(s.elapsed().as_micros() as u64); }
                }
            }));
        }
        for h in hs { h.await; }
        let mut l = lat.borrow_mut(); l.sort_unstable();
        println!("{},{},{},{}", a[7..].join(","), l.len() as u64 * 1000 / ms, l[l.len() / 2], l[l.len() * 99 / 100]);
    });
}
