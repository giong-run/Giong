//! A model's engines and their slots, shared by every worker: a request
//! takes a slot of one engine before it is sent and gives it back when its
//! answer has ended. When every slot is taken, requests wait in one FIFO
//! queue and each goes to the first engine that frees a slot (late
//! binding), not to an engine picked when it arrived.
//!
//! The state is behind one `std::sync::Mutex`, held for a few instructions
//! by each take and give-back; a waiting request is woken through a
//! oneshot channel, on whichever worker it waits on.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use giong::sync::oneshot;

use crate::error::{Error, ErrorKind};

pub(crate) struct Pool {
    /// The model's name, for errors.
    name: String,
    /// Each backend's slots.
    slots: Vec<u32>,
    state: Mutex<State>,
    /// Streamed answers the engine broke off (`GIONG-E4415`).
    broken: AtomicU64,
}

struct State {
    in_flight: Vec<u32>,
    waiters: VecDeque<Waiter>,
    next_waiter: u64,
    /// Where the next search for a free backend starts, so that equally
    /// loaded backends take turns.
    turn: usize,
}

struct Waiter {
    id: u64,
    tx: oneshot::Sender<usize>,
}

/// A slot of one backend, given back when dropped.
pub(crate) struct Slot {
    pool: Arc<Pool>,
    backend: usize,
}

impl Slot {
    pub(crate) fn backend(&self) -> usize {
        self.backend
    }

    /// Counts an answer the engine broke off in the middle.
    pub(crate) fn note_broken(&self) {
        self.pool.broken.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.pool.give_back(self.backend);
    }
}

impl Pool {
    pub(crate) fn new(name: String, slots: Vec<u32>) -> Pool {
        let n = slots.len();
        Pool {
            name,
            slots,
            state: Mutex::new(State {
                in_flight: vec![0; n],
                waiters: VecDeque::new(),
                next_waiter: 0,
                turn: 0,
            }),
            broken: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // No code panics while holding the lock; a poisoned lock would only
        // come from a panic in the allocator.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A slot of the least loaded backend with one free, or `None`.
    fn pick(&self, st: &mut State) -> Option<usize> {
        let n = self.slots.len();
        let mut best: Option<usize> = None;
        for i in 0..n {
            let b = (st.turn + i) % n;
            let (used, cap) = (st.in_flight[b], self.slots[b]);
            if used >= cap {
                continue;
            }
            // Load as a fraction of the slots, compared without division.
            let better = match best {
                None => true,
                Some(o) => {
                    u64::from(used) * u64::from(self.slots[o])
                        < u64::from(st.in_flight[o]) * u64::from(cap)
                }
            };
            if better {
                best = Some(b);
            }
        }
        let b = best?;
        st.in_flight[b] += 1;
        st.turn = (b + 1) % n;
        Some(b)
    }

    /// Takes a slot: at once if a backend has one free and nobody waits
    /// before this request; otherwise after waiting in the queue, at most
    /// `max_wait`.
    ///
    /// Cancel safe: dropped while it waits, the request leaves the queue,
    /// and a slot handed to it in the meantime goes to the next one.
    pub(crate) async fn take(
        self: &Arc<Self>,
        max_waiting: usize,
        max_wait: Duration,
    ) -> Result<Slot, Error> {
        let (id, rx) = {
            let mut st = self.lock();
            if st.waiters.is_empty() {
                if let Some(backend) = self.pick(&mut st) {
                    return Ok(Slot {
                        pool: self.clone(),
                        backend,
                    });
                }
            }
            if st.waiters.len() >= max_waiting {
                return Err(Error::new(
                    ErrorKind::QueueFull,
                    format!(
                        "model \"{}\": {} slots busy, {} requests waiting (max_waiting {max_waiting})",
                        self.name,
                        self.slots.iter().sum::<u32>(),
                        st.waiters.len()
                    ),
                ));
            }
            let id = st.next_waiter;
            st.next_waiter += 1;
            let (tx, rx) = oneshot::channel();
            st.waiters.push_back(Waiter { id, tx });
            (id, rx)
        };
        let mut wait = Waiting {
            pool: self,
            id,
            rx: Some(rx),
        };
        let rx = wait.rx.as_mut().expect("set above");
        match giong::time::timeout(max_wait, rx).await {
            Ok(Ok(backend)) => {
                wait.rx = None;
                Ok(Slot {
                    pool: self.clone(),
                    backend,
                })
            }
            // The sender is only dropped by `give_back` after a send, or with
            // the pool: neither leaves the receiver without a value.
            Ok(Err(_)) | Err(_) => {
                drop(wait);
                Err(Error::new(
                    ErrorKind::QueueTimeout,
                    format!(
                        "model \"{}\": no slot came free within {max_wait:?}",
                        self.name
                    ),
                ))
            }
        }
    }

    fn give_back(&self, backend: usize) {
        let mut st = self.lock();
        // The freed slot goes to the first waiter still waiting.
        while let Some(w) = st.waiters.pop_front() {
            if w.tx.send(backend).is_ok() {
                return;
            }
        }
        st.in_flight[backend] -= 1;
    }

    /// Requests waiting for a slot.
    pub(crate) fn waiting(&self) -> usize {
        self.lock().waiters.len()
    }

    /// Streamed answers broken off so far.
    pub(crate) fn broken(&self) -> u64 {
        self.broken.load(Ordering::Relaxed)
    }

    /// Slots taken, per backend.
    pub(crate) fn in_flight(&self) -> Vec<u32> {
        self.lock().in_flight.clone()
    }
}

/// A place in the queue; dropped before a slot arrived, it leaves the
/// queue, and dropped with a slot it did not take, it gives the slot back.
struct Waiting<'a> {
    pool: &'a Arc<Pool>,
    id: u64,
    rx: Option<oneshot::Receiver<usize>>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let Some(mut rx) = self.rx.take() else {
            return;
        };
        {
            let mut st = self.pool.lock();
            if let Some(i) = st.waiters.iter().position(|w| w.id == self.id) {
                st.waiters.remove(i);
                return;
            }
        }
        // Not in the queue: a slot was sent (or is being sent) to it.
        if let Ok(backend) = rx.try_recv() {
            self.pool.give_back(backend);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(slots: &[u32]) -> Arc<Pool> {
        Arc::new(Pool::new("m".into(), slots.to_vec()))
    }

    #[test]
    fn spreads_by_load_then_queues_then_hands_over() {
        giong::block_on(async {
            let p = pool(&[1, 2]);
            let a = p.take(4, Duration::from_secs(5)).await.unwrap();
            let b = p.take(4, Duration::from_secs(5)).await.unwrap();
            let c = p.take(4, Duration::from_secs(5)).await.unwrap();
            let mut used = [a.backend(), b.backend(), c.backend()];
            used.sort_unstable();
            assert_eq!(used, [0, 1, 1]);
            assert_eq!(p.in_flight(), vec![1, 2]);
            // Full: the next one waits, and gets the first slot freed.
            let p2 = p.clone();
            let waiter = giong::spawn(async move { p2.take(4, Duration::from_secs(5)).await });
            giong::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(p.waiting(), 1);
            let freed = a.backend();
            drop(a);
            let d = waiter.await.unwrap().unwrap();
            assert_eq!(d.backend(), freed);
            assert_eq!(p.waiting(), 0);
            drop((b, c, d));
            assert_eq!(p.in_flight(), vec![0, 0]);
        });
    }

    #[test]
    fn a_full_queue_refuses_and_a_long_wait_times_out() {
        giong::block_on(async {
            let p = pool(&[1]);
            let a = p.take(1, Duration::from_secs(5)).await.unwrap();
            let p2 = p.clone();
            let waiter =
                giong::spawn(async move { p2.take(1, Duration::from_millis(50)).await.err() });
            giong::time::sleep(Duration::from_millis(10)).await;
            let full = p.take(1, Duration::from_secs(5)).await.err().unwrap();
            assert_eq!(full.kind(), ErrorKind::QueueFull);
            let late = waiter.await.unwrap().unwrap();
            assert_eq!(late.kind(), ErrorKind::QueueTimeout);
            assert_eq!(p.waiting(), 0);
            drop(a);
            assert_eq!(p.in_flight(), vec![0]);
        });
    }

    #[test]
    fn a_dropped_waiter_leaves_the_queue() {
        giong::block_on(async {
            let p = pool(&[1]);
            let a = p.take(4, Duration::from_secs(5)).await.unwrap();
            {
                let fut = p.take(4, Duration::from_secs(5));
                let _ = giong::time::timeout(Duration::from_millis(10), fut).await;
            }
            assert_eq!(p.waiting(), 0);
            drop(a);
            assert_eq!(p.in_flight(), vec![0]);
            let b = p.take(4, Duration::from_secs(5)).await.unwrap();
            assert_eq!(b.backend(), 0);
        });
    }
}
