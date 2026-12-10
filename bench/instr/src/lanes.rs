//! Wake-path study cases (`--features lanes`): the channels and waiting
//! primitives used between tasks of one worker, next to the `!Send`
//! channels of `giong::sync::local` doing the same work. Not in the
//! baseline.

use std::cell::Cell;
use std::rc::Rc;

use giong::sync::{local, mpsc};

use crate::Meter;

/// Sends more than any case receives; a producer stops when the receiver
/// is gone.
const PLENTY: u64 = 1 << 20;

pub async fn pingpong(m: &Meter) {
    let (tx1, mut rx1) = mpsc::unbounded::<u64>();
    let (tx2, mut rx2) = mpsc::unbounded::<u64>();
    let peer = giong::spawn(async move {
        while let Some(v) = rx1.recv().await {
            if tx2.send(v + 1).is_err() {
                return;
            }
        }
    });
    let mut v = 0;
    for _ in m.iter() {
        tx1.send(v).expect("the peer is alive");
        v = rx2.recv().await.expect("answered");
    }
    std::hint::black_box(v);
    drop(tx1);
    let _ = peer.await;
}

pub async fn pingpong_local(m: &Meter) {
    let (tx1, mut rx1) = local::unbounded::<u64>();
    let (tx2, mut rx2) = local::unbounded::<u64>();
    let peer = giong::spawn(async move {
        while let Some(v) = rx1.recv().await {
            if tx2.send(v + 1).is_err() {
                return;
            }
        }
    });
    let mut v = 0;
    for _ in m.iter() {
        tx1.send(v).expect("the peer is alive");
        v = rx2.recv().await.expect("answered");
    }
    std::hint::black_box(v);
    drop(tx1);
    let _ = peer.await;
}

pub async fn mpsc_stream(m: &Meter) {
    let (tx, mut rx) = mpsc::unbounded::<u64>();
    let prod = giong::spawn(async move {
        for i in 0..PLENTY {
            if tx.send(i).is_err() {
                return;
            }
            if i % 64 == 63 {
                giong::yield_now().await;
            }
        }
    });
    for _ in m.iter() {
        std::hint::black_box(rx.recv().await.expect("a value"));
    }
    drop(rx);
    let _ = prod.await;
}

pub async fn mpsc_stream_local(m: &Meter) {
    let (tx, mut rx) = local::unbounded::<u64>();
    let prod = giong::spawn(async move {
        for i in 0..PLENTY {
            if tx.send(i).is_err() {
                return;
            }
            if i % 64 == 63 {
                giong::yield_now().await;
            }
        }
    });
    for _ in m.iter() {
        std::hint::black_box(rx.recv().await.expect("a value"));
    }
    drop(rx);
    let _ = prod.await;
}

pub async fn bounded4(m: &Meter) {
    let (tx, mut rx) = mpsc::bounded::<u64>(128);
    let mut prods = Vec::new();
    for _ in 0..4 {
        let tx = tx.clone();
        prods.push(giong::spawn(async move {
            for i in 0..PLENTY {
                if tx.send(i).await.is_err() {
                    return;
                }
            }
        }));
    }
    drop(tx);
    for _ in m.iter() {
        std::hint::black_box(rx.recv().await.expect("a value"));
    }
    drop(rx);
    for p in prods {
        let _ = p.await;
    }
}

pub async fn bounded4_local(m: &Meter) {
    let (tx, mut rx) = local::bounded::<u64>(128);
    let tx = Rc::new(tx);
    let mut prods = Vec::new();
    for _ in 0..4 {
        let tx = tx.clone();
        prods.push(giong::spawn(async move {
            for i in 0..PLENTY {
                if tx.send(i).await.is_err() {
                    return;
                }
            }
        }));
    }
    drop(tx);
    for _ in m.iter() {
        std::hint::black_box(rx.recv().await.expect("a value"));
    }
    drop(rx);
    for p in prods {
        let _ = p.await;
    }
}

pub async fn channel_local(m: &Meter) {
    let (to_echo, mut echo_rx) = local::bounded::<u64>(16);
    let (back, mut rx) = local::bounded::<u64>(16);
    let echo = giong::spawn(async move {
        while let Some(v) = echo_rx.recv().await {
            if back.send(v).await.is_err() {
                return;
            }
        }
    });
    for i in m.iter() {
        to_echo.send(i).await.expect("the echo task is alive");
        std::hint::black_box(rx.recv().await.expect("echoed"));
    }
    drop(to_echo);
    let _ = echo.await;
}

pub async fn mutex(m: &Meter) {
    let lock = giong::sync::Mutex::new(0u64);
    for i in m.iter() {
        *lock.lock().await += i;
    }
    std::hint::black_box(lock.into_inner());
}

pub async fn notify(m: &Meter) {
    let n = giong::sync::Notify::new();
    for _ in m.iter() {
        n.notify_one();
        n.notified().await;
    }
}

/// `pingpong` while 64 other tasks yield in a loop: the run queue is long
/// when the peer is woken, as on a busy server.
pub async fn rr_busy(m: &Meter) {
    let stop = Rc::new(Cell::new(false));
    let mut busy = Vec::new();
    for _ in 0..64 {
        let stop = stop.clone();
        busy.push(giong::spawn(async move {
            while !stop.get() {
                giong::yield_now().await;
            }
        }));
    }
    pingpong(m).await;
    stop.set(true);
    for b in busy {
        let _ = b.await;
    }
}
