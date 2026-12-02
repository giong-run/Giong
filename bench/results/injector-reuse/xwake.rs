// Cross-worker ping-pong over giong channels: every message wakes a task on
// the other worker through its injector.
use std::time::Instant;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
struct Count;
static ALLOCS: AtomicU64 = AtomicU64::new(0);
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 { ALLOCS.fetch_add(1, Relaxed); System.alloc(l) }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) { System.dealloc(p, l) }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 { ALLOCS.fetch_add(1, Relaxed); System.realloc(p, l, n) }
}
#[global_allocator]
static A: Count = Count;
fn main() {
    let n: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(200_000);
    let rt = giong::Builder::new().workers(2).build().unwrap();
    let h = rt.handle();
    let (to1, rx1) = giong::sync::mpsc::bounded::<u64>(64);
    let (to0, rx0) = giong::sync::mpsc::bounded::<u64>(64);
    let rx1 = std::sync::Mutex::new(Some(rx1));
    let rx0 = std::sync::Mutex::new(Some(rx0));
    let to1 = std::sync::Mutex::new(Some(to1));
    let to0 = std::sync::Mutex::new(Some(to0));
    rt.run(move |w| {
        let h = h.clone();
        let mine = if w == 0 { (to1.lock().unwrap().take(), rx0.lock().unwrap().take(), None, None) } else { (None, None, to0.lock().unwrap().take(), rx1.lock().unwrap().take()) };
        async move {
            match mine {
                (Some(tx), Some(mut rx), None, None) => {
                    let a0 = ALLOCS.load(Relaxed);
                    let t = Instant::now();
                    for i in 0..n {
                        tx.send(i).await.unwrap();
                        let v = rx.recv().await.unwrap();
                        assert_eq!(v, i);
                    }
                    let el = t.elapsed();
                    let allocs = ALLOCS.load(Relaxed) - a0;
                    println!("{n} round trips: {:?}, {:.0} ns each, {:.3} allocations each", el, el.as_nanos() as f64 / n as f64, allocs as f64 / n as f64);
                    h.shutdown();
                }
                (None, None, Some(tx), Some(mut rx)) => {
                    while let Some(v) = rx.recv().await {
                        if tx.send(v).await.is_err() { break; }
                    }
                }
                _ => {}
            }
            giong::shutdown_signal().await;
        }
    }).unwrap();
}
