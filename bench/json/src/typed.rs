//! The same documents read into and written from typed structs through
//! serde: giong_json::serde against serde_json. The structs are
//! serde-rs/json-benchmark's own (the owned-string `copy` variant),
//! fetched with the documents by ../json.sh into data/jb-src and included
//! at the crate root by main.rs (they refer to each other as `crate::`).

use std::hint::black_box;
use std::time::Duration;

use crate::{canada, copy};
use crate::fastest;

fn rows<T>(name: &str, text: &str, runs: usize)
where
    T: serde::Serialize + for<'de> serde::Deserialize<'de>,
{
    // `PROF=<giong|serde>-<parse|write>`: only that, many times, for a
    // profiler.
    if let Ok(what) = std::env::var("PROF") {
        let v: T = serde_json::from_str(text).unwrap();
        for _ in 0..50 {
            match what.as_str() {
                "giong-parse" => drop(black_box(giong_json::serde::from_str::<T>(text).unwrap())),
                "serde-parse" => drop(black_box(serde_json::from_str::<T>(text).unwrap())),
                "giong-write" => drop(black_box(giong_json::serde::to_vec(&v).unwrap())),
                "giong-write-string" => drop(black_box(giong_json::serde::to_string(&v).unwrap())),
                _ => drop(black_box(serde_json::to_string(&v).unwrap())),
            }
        }
        std::process::exit(0);
    }
    let ours: T = giong_json::serde::from_str(text).expect("giong-json reads the document");
    let theirs: T = serde_json::from_str(text).expect("serde_json reads the document");
    // Both read the same values and write the same text.
    let written = giong_json::serde::to_string(&ours).unwrap();
    assert_eq!(
        written,
        serde_json::to_string(&theirs).unwrap(),
        "{name}: the two write different text"
    );
    let mbs = |d: Duration| text.len() as f64 / d.as_secs_f64() / 1e6;
    let (mut po, mut pt, mut wo, mut wt) =
        (Duration::MAX, Duration::MAX, Duration::MAX, Duration::MAX);
    for _ in 0..3 {
        po = po.min(fastest(runs / 3, || {
            giong_json::serde::from_str::<T>(black_box(text)).unwrap()
        }));
        pt = pt.min(fastest(runs / 3, || {
            serde_json::from_str::<T>(black_box(text)).unwrap()
        }));
        wo = wo.min(fastest(runs / 3, || {
            giong_json::serde::to_vec(black_box(&ours)).unwrap()
        }));
        wt = wt.min(fastest(runs / 3, || {
            serde_json::to_vec(black_box(&theirs)).unwrap()
        }));
    }
    let n = text.len();
    println!(
        "{name}\t{n}\tparse-struct\t{:.0}\t{:.0}\tMB/s\t{:.2}",
        mbs(po),
        mbs(pt),
        mbs(po) / mbs(pt)
    );
    println!(
        "{name}\t{n}\twrite-struct\t{:.0}\t{:.0}\tMB/s\t{:.2}",
        mbs(wo),
        mbs(wt),
        mbs(wo) / mbs(wt)
    );
}

/// The struct rows of one document, by its name.
pub fn bench(name: &str, text: &str, runs: usize) {
    match name {
        "canada" => rows::<canada::Canada>(name, text, runs),
        "citm_catalog" => rows::<copy::citm_catalog::CitmCatalog>(name, text, runs),
        "twitter" => rows::<copy::twitter::Twitter>(name, text, runs),
        _ => {}
    }
}
