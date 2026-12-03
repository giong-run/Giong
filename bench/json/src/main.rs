//! `json-bench <file>...`: for each file, parse and write with giong-json
//! and serde_json, the two alternated, the fastest of RUNS runs each, in
//! MB/s of JSON text; the heap each parsed document holds and the
//! allocations parsing it took; then a small JSON-RPC message, in ns per
//! call.
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// The system allocator, counting live bytes and allocations.
struct Counting;
mod typed;

// serde-rs/json-benchmark's structs, for typed.rs.
#[macro_use]
#[path = "../data/jb-src/enums.rs"]
#[allow(dead_code, clippy::all)]
mod enums;
#[path = "../data/jb-src/canada.rs"]
#[allow(dead_code, clippy::all)]
mod canada;
#[path = "../data/jb-src/color.rs"]
#[allow(dead_code, clippy::all)]
mod color;
#[path = "../data/jb-src/copy/mod.rs"]
#[allow(dead_code, clippy::all)]
mod copy;
#[path = "../data/jb-src/empty.rs"]
#[allow(dead_code, clippy::all)]
mod empty;
#[path = "../data/jb-src/prim_str.rs"]
#[allow(dead_code, clippy::all)]
mod prim_str;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.fetch_add(l.size(), Relaxed);
        ALLOCS.fetch_add(1, Relaxed);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Relaxed);
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        LIVE.fetch_add(new, Relaxed);
        LIVE.fetch_sub(l.size(), Relaxed);
        ALLOCS.fetch_add(1, Relaxed);
        System.realloc(p, l, new)
    }
}

#[global_allocator]
static A: Counting = Counting;

/// The heap bytes `f`'s result holds, and the allocations made.
fn heap<T>(f: impl FnOnce() -> T) -> (usize, usize, T) {
    let (live, allocs) = (LIVE.load(Relaxed), ALLOCS.load(Relaxed));
    let v = f();
    (LIVE.load(Relaxed) - live, ALLOCS.load(Relaxed) - allocs, v)
}

fn fastest<T>(runs: usize, mut f: impl FnMut() -> T) -> Duration {
    let mut best = Duration::MAX;
    for _ in 0..runs {
        let t = Instant::now();
        black_box(f());
        best = best.min(t.elapsed());
    }
    best
}

fn main() {
    let runs: usize = std::env::var("RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);
    if std::env::var("PROF").is_ok() {
        // typed.rs's profiling mode: nothing else runs.
        for path in std::env::args().skip(1) {
            let text = std::fs::read_to_string(&path).expect("read the file");
            let name = path.rsplit('/').next().unwrap().trim_end_matches(".json");
            typed::bench(name, &text, 0);
        }
        return;
    }
    println!("case\tbytes\top\tgiong_json\tserde_json\tunit\tratio");
    for path in std::env::args().skip(1) {
        let text = std::fs::read_to_string(&path).expect("read the file");
        let name = path
            .rsplit('/')
            .next()
            .unwrap()
            .trim_end_matches(".json")
            .to_owned();
        let (ours_heap, ours_allocs, ours) = heap(|| giong_json::parse(&text).unwrap());
        let (theirs_heap, theirs_allocs, theirs) =
            heap(|| serde_json::from_str::<serde_json::Value>(&text).unwrap());
        // The same document both ways.
        let back: serde_json::Value = serde_json::from_str(&giong_json::to_string(&ours)).unwrap();
        assert!(back == theirs, "{name}: giong-json wrote another document");
        let mbs = |d: Duration| text.len() as f64 / d.as_secs_f64() / 1e6;
        let (mut po, mut pt, mut wo, mut wt) =
            (Duration::MAX, Duration::MAX, Duration::MAX, Duration::MAX);
        for _ in 0..3 {
            po = po.min(fastest(runs / 3, || {
                giong_json::parse(black_box(&text)).unwrap()
            }));
            pt = pt.min(fastest(runs / 3, || {
                serde_json::from_str::<serde_json::Value>(black_box(&text)).unwrap()
            }));
            wo = wo.min(fastest(runs / 3, || {
                giong_json::to_string(black_box(&ours))
            }));
            wt = wt.min(fastest(runs / 3, || {
                serde_json::to_string(black_box(&theirs)).unwrap()
            }));
        }
        let n = text.len();
        println!(
            "{name}\t{n}\tparse\t{:.0}\t{:.0}\tMB/s\t{:.2}",
            mbs(po),
            mbs(pt),
            mbs(po) / mbs(pt)
        );
        println!(
            "{name}\t{n}\twrite\t{:.0}\t{:.0}\tMB/s\t{:.2}",
            mbs(wo),
            mbs(wt),
            mbs(wo) / mbs(wt)
        );
        typed::bench(&name, &text, runs);
        let r = |a: usize, b: usize| b as f64 / a as f64;
        println!(
            "{name}\t{n}\theap\t{ours_heap}\t{theirs_heap}\tbytes\t{:.2}",
            r(ours_heap, theirs_heap)
        );
        println!(
            "{name}\t{n}\tallocs\t{ours_allocs}\t{theirs_allocs}\tcount\t{:.2}",
            r(ours_allocs, theirs_allocs)
        );
    }
    // A JSON-RPC call as giong-mcp receives one, and its reply.
    let call = r#"{"jsonrpc":"2.0","id":17,"method":"tools/call","params":{"name":"stats","arguments":{"since":"5m","limit":20,"ratio":0.25,"routes":["/api/users","/api/orders"],"verbose":false}}}"#;
    let n = call.len();
    let iters = 20_000;
    let per = |d: Duration| d.as_nanos() as f64 / iters as f64;
    let (mut o, mut t) = (Duration::MAX, Duration::MAX);
    for _ in 0..5 {
        o = o.min(fastest(5, || {
            for _ in 0..iters {
                let v = giong_json::parse(black_box(call)).unwrap();
                let reply = giong_json::json!({ "jsonrpc": "2.0", "id": v["id"], "result": { "content": [ { "type": "text", "text": v["params"]["name"] } ] } });
                black_box(giong_json::to_string(&reply));
            }
        }));
        t = t.min(fastest(5, || {
            for _ in 0..iters {
                let v: serde_json::Value = serde_json::from_str(black_box(call)).unwrap();
                let reply = serde_json::json!({ "jsonrpc": "2.0", "id": v["id"], "result": { "content": [ { "type": "text", "text": v["params"]["name"] } ] } });
                black_box(serde_json::to_string(&reply).unwrap());
            }
        }));
    }
    println!(
        "rpc_call\t{n}\tparse+reply\t{:.0}\t{:.0}\tns\t{:.2}",
        per(o),
        per(t),
        per(t) / per(o)
    );
}
