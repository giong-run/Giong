//! A model's engines and their slots, shared by every worker: a request
//! takes a slot of one engine before it is sent and gives it back when its
//! answer has ended. Which engine a request goes to is the model's
//! [`Policy`]. When every slot is taken, requests wait in one FIFO queue
//! and each goes to the first engine that frees a slot (late binding), not
//! to an engine picked when it arrived.
//!
//! An engine that cannot be reached, answers `502`, `503` or `504`, or
//! breaks a stream off is set aside for a second, then two, four, up to
//! thirty, and its requests go to the others; after that time one request
//! at a time tries it again, and the first that succeeds brings it back.
//!
//! The state is behind one `std::sync::Mutex`, held for a few instructions
//! by each take and give-back; a waiting request is woken through a
//! oneshot channel, on whichever worker it waits on.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use giong::sync::oneshot;

use crate::config::Policy;
use crate::error::{Error, ErrorKind};
use crate::route::{self, Affinity, Prompt};

/// The first time an engine is set aside after a failure.
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
/// The longest.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

pub(crate) struct Pool {
    /// The model's name, for errors.
    name: String,
    /// Each backend's URL, for errors.
    urls: Vec<String>,
    /// Each backend's slots.
    slots: Vec<u32>,
    total_slots: u64,
    policy: Policy,
    /// The key of the prompt hashes.
    key: u64,
    state: Mutex<State>,
    /// Streamed answers the engine broke off (`GIONG-E4415`).
    broken: AtomicU64,
}

struct State {
    in_flight: Vec<u32>,
    health: Vec<Health>,
    waiters: VecDeque<Waiter>,
    next_waiter: u64,
    /// Where the next search for a free backend starts, so that equally
    /// loaded backends take turns.
    turn: usize,
    affinity: Affinity,
}

#[derive(Debug, Clone, Copy, Default)]
struct Health {
    /// Failures since the last success.
    fails: u32,
    /// Set aside until then.
    out_until: Option<Instant>,
}

struct Waiter {
    id: u64,
    tx: oneshot::Sender<usize>,
}

/// A slot of one backend, given back when dropped.
pub(crate) struct Slot {
    pool: Arc<Pool>,
    backend: usize,
    /// What the engine did with the request, when the gateway knows.
    outcome: Option<bool>,
}

impl Slot {
    pub(crate) fn backend(&self) -> usize {
        self.backend
    }

    /// The engine answered: if it had failed before, it is back.
    pub(crate) fn succeeded(&mut self) {
        self.outcome = Some(true);
    }

    /// The engine could not be reached or answered `502`, `503` or `504`:
    /// it is set aside when the slot is given back.
    pub(crate) fn failed(&mut self) {
        self.outcome = Some(false);
    }

    /// Counts an answer the engine broke off in the middle, and sets the
    /// engine aside.
    pub(crate) fn note_broken(&mut self) {
        self.pool.broken.fetch_add(1, Ordering::Relaxed);
        self.outcome = Some(false);
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.pool.give_back(self.backend, self.outcome);
    }
}

impl Pool {
    pub(crate) fn new(name: String, urls: Vec<String>, slots: Vec<u32>, policy: Policy) -> Pool {
        let n = slots.len();
        Pool {
            name,
            urls,
            total_slots: slots.iter().map(|&s| u64::from(s)).sum(),
            slots,
            policy,
            key: route::random_key(),
            state: Mutex::new(State {
                in_flight: vec![0; n],
                health: vec![Health::default(); n],
                waiters: VecDeque::new(),
                next_waiter: 0,
                turn: 0,
                affinity: Affinity::default(),
            }),
            broken: AtomicU64::new(0),
        }
    }

    /// The prompt of `body` as this pool routes on it, or `None` when its
    /// policy does not look at prompts.
    pub(crate) fn prompt(
        &self,
        body: &[u8],
        spans: &[Option<std::ops::Range<usize>>],
    ) -> Option<Prompt> {
        (self.policy == Policy::PrefixAffinity).then(|| Prompt::new(self.key, body, spans))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // No code panics while holding the lock; a poisoned lock would only
        // come from a panic in the allocator.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether `b` may be sent a request now: a free slot, not set aside,
    /// and, when it is being tried again, no other request on it.
    fn open(&self, st: &State, b: usize, now: &mut Option<Instant>) -> bool {
        if st.in_flight[b] >= self.slots[b] {
            return false;
        }
        let h = st.health[b];
        if h.fails == 0 {
            return true;
        }
        if let Some(until) = h.out_until {
            if *now.get_or_insert_with(Instant::now) < until {
                return false;
            }
        }
        st.in_flight[b] == 0
    }

    /// Whether every backend is set aside now.
    fn all_out(&self, st: &State) -> bool {
        let now = Instant::now();
        st.health
            .iter()
            .all(|h| h.out_until.is_some_and(|until| now < until))
    }

    /// The least loaded open backend not in `tried`.
    fn least_loaded(
        &self,
        st: &State,
        tried: &[usize],
        now: &mut Option<Instant>,
    ) -> Option<usize> {
        let n = self.slots.len();
        let mut best: Option<usize> = None;
        for i in 0..n {
            let b = (st.turn + i) % n;
            if tried.contains(&b) || !self.open(st, b, now) {
                continue;
            }
            // Load as a fraction of the slots, compared without division.
            let better = match best {
                None => true,
                Some(o) => {
                    u64::from(st.in_flight[b]) * u64::from(self.slots[o])
                        < u64::from(st.in_flight[o]) * u64::from(self.slots[b])
                }
            };
            if better {
                best = Some(b);
            }
        }
        best
    }

    /// Whether one more request on `b` keeps it within 1.25 times its
    /// share (by slots) of the requests in flight, rounded up, so that a
    /// lone request may go anywhere (consistent hashing with bounded
    /// loads: Mirrokni, Thorup and Zadimoghaddam, 2018).
    fn within_bound(&self, st: &State, b: usize) -> bool {
        let total: u64 = st.in_flight.iter().map(|&n| u64::from(n)).sum();
        let share = (5 * (total + 1) * u64::from(self.slots[b])).div_ceil(4 * self.total_slots);
        u64::from(st.in_flight[b]) < share
    }

    /// Picks a backend for a request by the model's policy and takes one
    /// of its slots, or `None` when no backend outside `tried` is open.
    fn pick(&self, st: &mut State, prompt: Option<&Prompt>, tried: &[usize]) -> Option<usize> {
        let n = self.slots.len();
        let mut now = None;
        let b = match self.policy {
            Policy::RoundRobin => (0..n)
                .map(|i| (st.turn + i) % n)
                .find(|&b| !tried.contains(&b) && self.open(st, b, &mut now)),
            Policy::LeastLoaded => self.least_loaded(st, tried, &mut now),
            Policy::PrefixAffinity => {
                let fits = |st: &State, b: usize, now: &mut Option<Instant>| {
                    !tried.contains(&b) && self.open(st, b, now) && self.within_bound(st, b)
                };
                // The engine that read the longest known part of the prompt.
                let known = prompt
                    .and_then(|p| st.affinity.find(p))
                    .map(|(b, _)| b)
                    .filter(|&b| fits(st, b, &mut now));
                // Else the first engine in the prompt's own order that is
                // within the bound.
                let hashed = || {
                    let key = prompt?.first()?;
                    let mut order: Vec<usize> = (0..n).collect();
                    order.sort_unstable_by_key(|&b| std::cmp::Reverse(route::rank(key, b)));
                    order.into_iter().find(|&b| fits(st, b, &mut now))
                };
                known
                    .or_else(hashed)
                    .or_else(|| self.least_loaded(st, tried, &mut now))
            }
        }?;
        st.in_flight[b] += 1;
        st.turn = (b + 1) % n;
        if let Some(p) = prompt {
            st.affinity.note(p, b);
        }
        Some(b)
    }

    /// Hands open slots to the requests at the head of the queue, while
    /// there are both.
    fn serve_waiters(&self, st: &mut State) {
        while !st.waiters.is_empty() {
            let mut now = None;
            let Some(b) = self.least_loaded(st, &[], &mut now) else {
                return;
            };
            st.in_flight[b] += 1;
            st.turn = (b + 1) % self.slots.len();
            // A waiter that is gone takes no slot: try the next one.
            loop {
                match st.waiters.pop_front() {
                    Some(w) => {
                        if w.tx.send(b).is_ok() {
                            break;
                        }
                    }
                    None => {
                        st.in_flight[b] -= 1;
                        return;
                    }
                }
            }
        }
    }

    /// Takes a slot: at once if a backend has one open and nobody waits
    /// before this request; otherwise after waiting in the queue, at most
    /// `max_wait`. A request that waited goes to the first engine with a
    /// slot open, whatever the policy.
    ///
    /// Cancel safe: dropped while it waits, the request leaves the queue,
    /// and a slot handed to it in the meantime goes to the next one.
    pub(crate) async fn take(
        self: &Arc<Self>,
        prompt: Option<&Prompt>,
        max_waiting: usize,
        max_wait: Duration,
    ) -> Result<Slot, Error> {
        let (id, rx) = {
            let mut st = self.lock();
            // An engine set aside may have come back since the last
            // give-back: let the queue have it first.
            self.serve_waiters(&mut st);
            if st.waiters.is_empty() {
                if let Some(backend) = self.pick(&mut st, prompt, &[]) {
                    return Ok(self.slot(backend));
                }
            }
            if self.all_out(&st) {
                return Err(self.no_engine(&st));
            }
            if st.waiters.len() >= max_waiting {
                return Err(Error::new(
                    ErrorKind::QueueFull,
                    format!(
                        "model \"{}\": {} slots busy, {} requests waiting (max_waiting {max_waiting})",
                        self.name,
                        self.total_slots,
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
                if let Some(p) = prompt {
                    self.lock().affinity.note(p, backend);
                }
                Ok(self.slot(backend))
            }
            // The sender is only dropped by `serve_waiters` after a send,
            // or with the pool: neither leaves the receiver without a value.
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

    /// A slot of an open backend not in `tried`, at once, or `None`: for
    /// sending a request again after an engine failed it. Never waits.
    pub(crate) fn try_take(
        self: &Arc<Self>,
        prompt: Option<&Prompt>,
        tried: &[usize],
    ) -> Option<Slot> {
        let mut st = self.lock();
        if !st.waiters.is_empty() {
            return None;
        }
        let b = self.pick(&mut st, prompt, tried)?;
        Some(self.slot(b))
    }

    fn slot(self: &Arc<Self>, backend: usize) -> Slot {
        Slot {
            pool: self.clone(),
            backend,
            outcome: None,
        }
    }

    /// `GIONG-E4402`, naming each engine and when it is tried again.
    fn no_engine(&self, st: &State) -> Error {
        let now = Instant::now();
        let engines: Vec<String> = self
            .urls
            .iter()
            .zip(&st.health)
            .map(|(url, h)| {
                let back = h
                    .out_until
                    .map_or(0, |t| t.saturating_duration_since(now).as_millis());
                format!("{url} ({} failures, tried again in {back} ms)", h.fails)
            })
            .collect();
        Error::new(
            ErrorKind::NoHealthyEngine,
            format!(
                "model \"{}\": every engine failed its last request: {}",
                self.name,
                engines.join(", ")
            ),
        )
    }

    fn give_back(&self, backend: usize, outcome: Option<bool>) {
        let mut st = self.lock();
        st.in_flight[backend] -= 1;
        let h = &mut st.health[backend];
        match outcome {
            Some(true) => *h = Health::default(),
            Some(false) => {
                h.fails = h.fails.saturating_add(1);
                let backoff = FIRST_BACKOFF
                    .saturating_mul(1 << (h.fails - 1).min(5))
                    .min(MAX_BACKOFF);
                h.out_until = Some(Instant::now() + backoff);
            }
            None => {}
        }
        self.serve_waiters(&mut st);
    }

    /// Requests waiting for a slot.
    pub(crate) fn waiting(&self) -> usize {
        self.lock().waiters.len()
    }

    /// Streamed answers broken off so far.
    pub(crate) fn broken(&self) -> u64 {
        self.broken.load(Ordering::Relaxed)
    }

    /// Per backend: slots taken, whether it is set aside now, and its
    /// failures since its last success.
    pub(crate) fn backends(&self) -> Vec<(u32, bool, u32)> {
        let st = self.lock();
        let now = Instant::now();
        st.in_flight
            .iter()
            .zip(&st.health)
            .map(|(&used, h)| (used, h.out_until.is_some_and(|t| now < t), h.fails))
            .collect()
    }

    /// Slots taken, per backend.
    #[cfg(test)]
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
            self.pool.give_back(backend, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::BLOCK;

    fn pool_with(slots: &[u32], policy: Policy) -> Arc<Pool> {
        Arc::new(Pool::new(
            "m".into(),
            (0..slots.len()).map(|i| format!("http://e{i}")).collect(),
            slots.to_vec(),
            policy,
        ))
    }

    fn pool(slots: &[u32]) -> Arc<Pool> {
        pool_with(slots, Policy::LeastLoaded)
    }

    const LONG: Duration = Duration::from_secs(5);

    #[test]
    fn spreads_by_load_then_queues_then_hands_over() {
        giong::block_on(async {
            let p = pool(&[1, 2]);
            let a = p.take(None, 4, LONG).await.unwrap();
            let b = p.take(None, 4, LONG).await.unwrap();
            let c = p.take(None, 4, LONG).await.unwrap();
            let mut used = [a.backend(), b.backend(), c.backend()];
            used.sort_unstable();
            assert_eq!(used, [0, 1, 1]);
            assert_eq!(p.in_flight(), vec![1, 2]);
            // Full: the next one waits, and gets the first slot freed.
            let p2 = p.clone();
            let waiter = giong::spawn(async move { p2.take(None, 4, LONG).await });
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
            let a = p.take(None, 1, LONG).await.unwrap();
            let p2 = p.clone();
            let waiter =
                giong::spawn(
                    async move { p2.take(None, 1, Duration::from_millis(50)).await.err() },
                );
            giong::time::sleep(Duration::from_millis(10)).await;
            let full = p.take(None, 1, LONG).await.err().unwrap();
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
            let a = p.take(None, 4, LONG).await.unwrap();
            {
                let fut = p.take(None, 4, LONG);
                let _ = giong::time::timeout(Duration::from_millis(10), fut).await;
            }
            assert_eq!(p.waiting(), 0);
            drop(a);
            assert_eq!(p.in_flight(), vec![0]);
            let b = p.take(None, 4, LONG).await.unwrap();
            assert_eq!(b.backend(), 0);
        });
    }

    #[test]
    fn round_robin_takes_turns_whatever_the_load() {
        giong::block_on(async {
            let p = pool_with(&[4, 4, 4], Policy::RoundRobin);
            let mut held = Vec::new();
            for want in [0, 1, 2, 0, 1] {
                let s = p.take(None, 4, LONG).await.unwrap();
                assert_eq!(s.backend(), want);
                held.push(s);
            }
        });
    }

    /// Five turns of conversation `c`: a system prompt every conversation
    /// shares, then its own messages, one block more each turn.
    fn turns(c: usize) -> Vec<String> {
        let system = "s".repeat(BLOCK * 2);
        let own = char::from(b'a' + c as u8).to_string();
        (1..=5)
            .map(|t| format!("{system}{}", own.repeat(BLOCK * t)))
            .collect()
    }

    fn prompt_of(p: &Pool, text: &str) -> Prompt {
        p.prompt(text.as_bytes(), &[Some(0..text.len())]).unwrap()
    }

    #[test]
    fn a_conversation_comes_back_to_its_engine() {
        giong::block_on(async {
            let p = pool_with(&[4, 4, 4, 4], Policy::PrefixAffinity);
            assert!(pool(&[1]).prompt(b"x", &[Some(0..1)]).is_none());
            // Eight agents at once, five turns each: the first turns spread
            // over the engines by load, and every later turn goes back to
            // the engine that read the turn before.
            let conversations: Vec<Vec<String>> = (1..=8).map(turns).collect();
            let mut home = Vec::new();
            let mut held = Vec::new();
            for t in &conversations {
                let s = p.take(Some(&prompt_of(&p, &t[0])), 4, LONG).await.unwrap();
                home.push(s.backend());
                held.push(s);
            }
            let mut spread = home.clone();
            spread.sort_unstable();
            spread.dedup();
            assert!(spread.len() >= 3, "{home:?}");
            drop(held);
            for turn in 1..5 {
                let mut held = Vec::new();
                for (t, &b) in conversations.iter().zip(&home) {
                    let s = p
                        .take(Some(&prompt_of(&p, &t[turn])), 4, LONG)
                        .await
                        .unwrap();
                    assert_eq!(s.backend(), b, "turn {turn}");
                    held.push(s);
                }
            }
        });
    }

    #[test]
    fn affinity_gives_way_to_load() {
        giong::block_on(async {
            let p = pool_with(&[4, 4], Policy::PrefixAffinity);
            // Eight requests with one prompt: within 1.25 times the
            // average, the second engine takes its share.
            let text = "a".repeat(BLOCK * 3);
            let mut held = Vec::new();
            for _ in 0..8 {
                held.push(p.take(Some(&prompt_of(&p, &text)), 4, LONG).await.unwrap());
            }
            assert_eq!(p.in_flight(), vec![4, 4]);
            // A lone request on an idle pool goes where its prompt says.
            drop(held);
            let s = p.take(Some(&prompt_of(&p, &text)), 4, LONG).await.unwrap();
            let again = s.backend();
            drop(s);
            let s = p.take(Some(&prompt_of(&p, &text)), 4, LONG).await.unwrap();
            assert_eq!(s.backend(), again);
        });
    }

    #[test]
    fn a_failed_engine_is_set_aside_then_tried_again() {
        giong::block_on(async {
            let p = pool(&[2, 2]);
            let mut a = p.take(None, 4, LONG).await.unwrap();
            let bad = a.backend();
            a.failed();
            drop(a);
            // Its requests go to the other one.
            let mut held = Vec::new();
            for _ in 0..2 {
                let s = p.take(None, 4, LONG).await.unwrap();
                assert_ne!(s.backend(), bad);
                held.push(s);
            }
            assert!(p.try_take(None, &[]).is_none());
            assert_eq!(p.backends()[bad], (0, true, 1));
            // Both out: refused at once, by name.
            held[0].failed();
            drop(held);
            let e = p.take(None, 4, LONG).await.err().unwrap();
            assert_eq!(e.kind(), ErrorKind::NoHealthyEngine);
            assert!(e.to_string().contains("http://e0 (1 failures"), "{e}");
            // A second later, one request at a time tries each again.
            giong::time::sleep(FIRST_BACKOFF + Duration::from_millis(50)).await;
            let mut s = p.take(None, 4, LONG).await.unwrap();
            let t = p.take(None, 4, LONG).await.unwrap();
            assert_ne!(s.backend(), t.backend());
            assert!(p.try_take(None, &[]).is_none());
            s.succeeded();
            let back = s.backend();
            drop(s);
            assert_eq!(p.backends()[back], (0, false, 0));
            let more: Vec<_> = (0..2).map(|_| p.try_take(None, &[]).unwrap()).collect();
            assert!(more.iter().all(|s| s.backend() == back));
        });
    }

    #[test]
    fn a_retry_skips_the_engines_tried() {
        giong::block_on(async {
            let p = pool(&[1, 1, 1]);
            let a = p.take(None, 4, LONG).await.unwrap();
            let b = p.try_take(None, &[a.backend()]).unwrap();
            assert_ne!(a.backend(), b.backend());
            let tried = [0, 1, 2];
            assert!(p.try_take(None, &tried).is_none());
        });
    }

    #[test]
    fn a_waiter_gets_an_engine_that_came_back() {
        giong::block_on(async {
            let p = pool(&[1, 1]);
            let mut a = p.take(None, 4, LONG).await.unwrap();
            let b = p.take(None, 4, LONG).await.unwrap();
            a.failed();
            drop(a);
            // One engine out, the other busy: the next request waits, and
            // is served by the engine that comes back, with no give-back
            // to wake it: the next take serves the queue first.
            let p2 = p.clone();
            let waiter = giong::spawn(async move { p2.take(None, 4, LONG).await });
            giong::time::sleep(FIRST_BACKOFF + Duration::from_millis(50)).await;
            assert_eq!(p.waiting(), 1);
            let p3 = p.clone();
            let late = giong::spawn(async move { p3.take(None, 4, LONG).await });
            let w = waiter.await.unwrap().unwrap();
            assert_ne!(w.backend(), b.backend());
            drop((b, w));
            drop(late.await.unwrap().unwrap());
            assert_eq!(p.in_flight(), vec![0, 0]);
        });
    }
}

#[cfg(test)]
mod timing {
    use super::*;

    /// `cargo test --release -p giong-gateway time_take -- --ignored --nocapture`:
    /// a take and give-back of a 34 KB request, by policy.
    #[test]
    #[ignore]
    fn time_take() {
        // BODY=file times a real request body, by its own prompt fields.
        let (text, span) = match std::env::var("BODY") {
            Ok(path) => {
                let body = std::fs::read(path).unwrap();
                let span = crate::scan::scan(&body).unwrap().prompt;
                (body, span.to_vec())
            }
            Err(_) => {
                let text: Vec<u8> = (0..34_000).map(|i| b'a' + (i * 7 % 26) as u8).collect();
                let span = vec![Some(0..text.len())];
                (text, span)
            }
        };
        for policy in [Policy::LeastLoaded, Policy::PrefixAffinity] {
            let p = Arc::new(Pool::new("m".into(), vec!["u".into()], vec![4096], policy));
            let n = 50_000;
            giong::block_on(async {
                let start = std::time::Instant::now();
                for _ in 0..n {
                    let prompt = p.prompt(std::hint::black_box(&text), &span);
                    let s = p
                        .take(prompt.as_ref(), 1, Duration::from_secs(1))
                        .await
                        .unwrap();
                    drop(s);
                }
                println!("{policy:?}: {:?} per take", start.elapsed() / n);
            });
        }
    }
}
