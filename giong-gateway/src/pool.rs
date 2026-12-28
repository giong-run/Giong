//! A model's engines and their slots, shared by every worker: a request
//! takes a slot of one engine before it is sent and gives it back when its
//! answer has ended. Which engine a request goes to is the model's
//! [`Policy`]. When every slot is taken, requests wait in one queue and
//! each goes to the first engine that frees a slot (late binding), not to
//! an engine picked when it arrived. The queue is first come, first
//! served, or, with [`QueueOrder::FairByKey`](crate::QueueOrder::FairByKey),
//! fair between API keys: the next slot goes to the waiting request of the
//! key served the fewest tokens so far.
//!
//! An engine that cannot be reached, answers `502`, `503` or `504`, or
//! breaks a stream off is set aside for a second, then two, four, up to
//! thirty, and its requests go to the others; after that time one request
//! at a time tries it again, and the first that succeeds brings it back.
//! An engine that says it is loading its model (a `503` that says so) is
//! not counted as failing: it is left alone for a second, or its
//! `Retry-After`, and requests wait in the queue for it rather than fail
//! when no other engine is open. Meanwhile its health URL is asked once a
//! second ([`crate::health`]), which brings it back, and wakes the queue,
//! as soon as it answers.
//!
//! The state is behind one `std::sync::Mutex`, held for a few instructions
//! by each take and give-back; a waiting request is woken through a
//! oneshot channel, on whichever worker it waits on.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use giong::companion::MadeUnder;
use giong::sync::oneshot;

use crate::config::Policy;
use crate::error::{Error, ErrorKind};
use crate::health::{self, Check, Probe};
use crate::route::{self, Affinity, Prompt};

/// The first time an engine is set aside after a failure.
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
/// The longest.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Which engines an error is about, where not all are for the request.
const THIS_ONES: &str = "this request's capability grants let it ask";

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
    /// How to ask each backend whether it is ready, when it is set aside or
    /// loading; empty: never asked (the tests of this module).
    checks: Vec<Check>,
    /// [`QueueOrder::FairByKey`](crate::QueueOrder::FairByKey): waiting
    /// requests go by their key's tokens served.
    fair: bool,
    /// The capability grants the gateway was made under, for what it asks an
    /// engine on its own account: not those of the request that failed there.
    grants: MadeUnder,
}

struct State {
    in_flight: Vec<u32>,
    health: Vec<Health>,
    /// In the order of their places.
    waiters: VecDeque<Waiter>,
    next_place: Place,
    /// Where the next search for a free backend starts, so that equally
    /// loaded backends take turns.
    turn: usize,
    affinity: Affinity,
    /// With a fair queue: each API key's tokens served so far, prompt
    /// tokens counting 1 and answer tokens 2 (its virtual token counter).
    served: Vec<u64>,
    /// With a fair queue: room to count each key's waiting requests in,
    /// when the queue is full.
    counts: Vec<u32>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Health {
    /// Failures since the last success.
    fails: u32,
    /// Set aside until then.
    out_until: Option<Instant>,
    /// It said it is loading its model: requests wait for it.
    loading: bool,
    /// A task asks its health URL.
    watched: bool,
    /// An engine the gateway starts itself that is not running: requests
    /// wait for it (and start it).
    held: bool,
    /// Its last failure was a provider refusing the backend's API key.
    refused: bool,
}

/// What became of a request on an engine, when the gateway knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Succeeded,
    Failed,
    /// A provider refused the backend's API key: set aside as a failed
    /// engine is, and said so to the requests refused meanwhile.
    Refused,
    /// It is loading its model: not to be asked again for this long.
    Loading(Duration),
}

/// What a waiting request is sent.
enum Handed {
    /// A slot of this backend.
    Slot(usize),
    /// Nothing: the queue was full, and its place went to a key with fewer
    /// requests waiting ([`Pool::make_room`]).
    GaveWay,
}

struct Waiter {
    place: Place,
    tx: oneshot::Sender<Handed>,
    /// The request's API key, and its prompt's tokens (estimated).
    ask: Ask,
    /// The backends that it may not be sent to ([`Pool::take_as`]).
    barred: Vec<usize>,
}

/// Who asks for a slot: an API key (its place among the gateway's keys, 0
/// without keys; the gateway's own jobs have the place after them), and the
/// tokens of its prompt, estimated; what a fair queue charges the key when
/// the request gets a slot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Ask {
    pub(crate) key: usize,
    pub(crate) tokens: u64,
}

impl Ask {
    /// The same request asking for a slot again (its engine was loading):
    /// its prompt is charged once, when it got its first slot.
    pub(crate) fn again(self) -> Ask {
        Ask {
            key: self.key,
            tokens: 0,
        }
    }
}

/// A slot of one backend, given back when dropped.
pub(crate) struct Slot {
    pool: Arc<Pool>,
    backend: usize,
    /// What the engine did with the request, when the gateway knows.
    outcome: Option<Outcome>,
    /// The request's place in line ([`Pool::take_at`]).
    place: Option<Place>,
}

/// When a request asked for its slot, among all that asked for one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Place(u64);

impl Slot {
    pub(crate) fn backend(&self) -> usize {
        self.backend
    }

    /// For [`Pool::take_at`], when the request may not go to this backend
    /// after all.
    pub(crate) fn place(&self) -> Option<Place> {
        self.place
    }

    /// The engine answered: if it had failed before, it is back.
    pub(crate) fn succeeded(&mut self) {
        self.outcome = Some(Outcome::Succeeded);
    }

    /// The engine could not be reached or answered `502`, `503` or `504`:
    /// it is set aside when the slot is given back.
    pub(crate) fn failed(&mut self) {
        self.outcome = Some(Outcome::Failed);
    }

    /// A provider answered `401` to the backend's API key: the engine is
    /// set aside as a failed one is, and while every engine of the model
    /// is, requests are refused with `GIONG-E4419` rather than `E4402`.
    pub(crate) fn refused(&mut self) {
        self.outcome = Some(Outcome::Refused);
    }

    /// The engine is loading its model: requests are kept off it for
    /// `wait`, and wait for it in the queue; it is not counted as failing.
    pub(crate) fn loading(&mut self, wait: Duration) {
        self.outcome = Some(Outcome::Loading(wait));
    }

    /// Counts an answer the engine broke off in the middle, and sets the
    /// engine aside.
    pub(crate) fn note_broken(&mut self) {
        self.pool.broken.fetch_add(1, Ordering::Relaxed);
        self.outcome = Some(Outcome::Failed);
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
                next_place: Place(0),
                turn: 0,
                affinity: Affinity::default(),
                served: Vec::new(),
                counts: Vec::new(),
            }),
            broken: AtomicU64::new(0),
            checks: Vec::new(),
            fair: false,
            grants: MadeUnder::new(),
        }
    }

    /// Orders the queue fairly
    /// ([`QueueOrder::FairByKey`](crate::QueueOrder::FairByKey)) between
    /// `places` API keys, the gateway's own jobs counted as one.
    pub(crate) fn with_fair_queue(mut self, places: usize) -> Pool {
        self.fair = true;
        self.state
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .served = vec![0; places.max(1)];
        self
    }

    /// Whether the queue is fair between keys.
    pub(crate) fn is_fair(&self) -> bool {
        self.fair
    }

    /// What each place of a fair queue was served.
    #[cfg(all(test, feature = "jobs"))]
    pub(crate) fn served(&self) -> Vec<u64> {
        self.lock().served.clone()
    }

    /// A fair queue's charge for an answer that ended with the engine's
    /// own count of its tokens: the answer's count twice, and the prompt's
    /// take the place of the estimate charged when the request got its
    /// slot, whichever of the two is larger.
    pub(crate) fn settle(&self, ask: Ask, input: u64, output: u64) {
        if !self.fair {
            return;
        }
        let mut st = self.lock();
        if let Some(c) = st.served.get_mut(ask.key) {
            *c = c
                .saturating_add(output.saturating_mul(2))
                .saturating_add(input)
                .saturating_sub(ask.tokens);
        }
    }

    /// Gives a key back the estimate charged when its request got a slot:
    /// the request came to no answer (an engine's error, a slot never used).
    pub(crate) fn refund(&self, ask: Ask) {
        if self.fair {
            Self::uncharge(&mut self.lock(), ask);
        }
    }

    fn uncharge(st: &mut State, ask: Ask) {
        if let Some(c) = st.served.get_mut(ask.key) {
            *c = c.saturating_sub(ask.tokens);
        }
    }

    /// A key's prompt tokens, when its request gets a slot.
    fn charge_start(&self, st: &mut State, ask: Ask) {
        if let Some(c) = st.served.get_mut(ask.key).filter(|_| self.fair) {
            *c = c.saturating_add(ask.tokens);
        }
    }

    /// The waiter to give a slot of `b` next: of those that may go there the
    /// first in line, or with a fair queue the first of the key served the
    /// least.
    fn next_waiter(&self, st: &mut State, b: usize) -> Option<Waiter> {
        let served = &st.served;
        let all = st.waiters.iter().enumerate();
        let mut may = all.filter(|(_, w)| !w.barred.contains(&b));
        let next = if self.fair {
            may.min_by_key(|(_, w)| served.get(w.ask.key).copied().unwrap_or(0))
        } else {
            may.next()
        };
        let i = next.map(|(i, _)| i)?;
        st.waiters.remove(i)
    }

    /// A full fair queue is shared between the keys that wait in it: when
    /// the key that arrives would still have fewer requests waiting than
    /// the key with the most, the newest waiting request of that key gives
    /// way to it (`GIONG-E4403`, as if it had arrived to the full queue
    /// itself). Otherwise one key's backlog would fill the queue, and
    /// every other key would be refused rather than wait its short turn.
    /// Whether room was made.
    fn make_room(&self, st: &mut State, key: usize) -> bool {
        if !self.fair {
            return false;
        }
        let mut counts = std::mem::take(&mut st.counts);
        counts.clear();
        counts.resize(st.served.len(), 0);
        for w in &st.waiters {
            if let Some(c) = counts.get_mut(w.ask.key) {
                *c += 1;
            }
        }
        let mine = counts.get(key).copied().unwrap_or(0);
        let most = counts
            .iter()
            .enumerate()
            .max_by_key(|(_, c)| **c)
            .map(|(k, c)| (k, *c));
        st.counts = counts;
        let Some((most, _)) = most.filter(|(_, c)| *c > mine + 1) else {
            return false;
        };
        let Some(i) = st.waiters.iter().rposition(|w| w.ask.key == most) else {
            return false;
        };
        if let Some(w) = st.waiters.remove(i) {
            // Gone already: its place is free all the same.
            let _ = w.tx.send(Handed::GaveWay);
        }
        true
    }

    /// A key that starts waiting while it has nothing waiting starts level
    /// with the keys waiting then (the least served of them), or, when
    /// none waits, with the most served: no credit for its quiet time.
    fn lift(&self, st: &mut State, key: usize) {
        if !self.fair || st.waiters.iter().any(|w| w.ask.key == key) {
            return;
        }
        let level = if st.waiters.is_empty() {
            st.served.iter().copied().max()
        } else {
            st.waiters
                .iter()
                .filter_map(|w| st.served.get(w.ask.key).copied())
                .min()
        };
        if let (Some(level), Some(c)) = (level, st.served.get_mut(key)) {
            *c = (*c).max(level);
        }
    }

    /// Asks each backend's health URL while it is set aside or loading.
    pub(crate) fn with_checks(mut self, checks: Vec<Check>) -> Pool {
        debug_assert_eq!(checks.len(), self.slots.len());
        self.checks = checks;
        self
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
        if h.held {
            return false;
        }
        if let Some(until) = h.out_until {
            if *now.get_or_insert_with(Instant::now) < until {
                return false;
            }
        }
        if h.fails == 0 && !h.loading {
            return true;
        }
        st.in_flight[b] == 0
    }

    /// Whether every backend that is not `barred` is set aside now, for
    /// failing: then a request gets `GIONG-E4402` at once. One that is loading
    /// its model is coming, and requests wait for it.
    fn all_out(&self, st: &State, barred: &[usize]) -> bool {
        let now = Instant::now();
        let out =
            |h: &Health| !h.loading && !h.held && h.out_until.is_some_and(|until| now < until);
        let mut all = st.health.iter().enumerate();
        all.all(|(b, h)| barred.contains(&b) || out(h))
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
    /// there are both. Whether a slot that is open now, if there is one, may
    /// go to a request that is not in the queue: nobody waits, or nobody who
    /// may be sent there.
    fn serve_waiters(&self, st: &mut State) -> bool {
        // Open, and barred to everyone in the queue.
        let mut unwanted = Vec::new();
        while !st.waiters.is_empty() {
            let mut now = None;
            let Some(b) = self.least_loaded(st, &unwanted, &mut now) else {
                return !unwanted.is_empty();
            };
            // A waiter that is gone takes no slot: try the next one.
            loop {
                let Some(w) = self.next_waiter(st, b) else {
                    unwanted.push(b);
                    break;
                };
                if w.tx.send(Handed::Slot(b)).is_ok() {
                    st.in_flight[b] += 1;
                    st.turn = (b + 1) % self.slots.len();
                    self.charge_start(st, w.ask);
                    break;
                }
            }
        }
        true
    }

    /// Takes a slot: at once if a backend has one open and nobody waits
    /// before this request; otherwise after waiting in the queue, at most
    /// `max_wait`. A request that waited goes to the first engine with a
    /// slot open, whatever the policy.
    ///
    /// Cancel safe: dropped while it waits, the request leaves the queue,
    /// and a slot handed to it in the meantime goes to the next one.
    #[cfg(test)]
    pub(crate) async fn take(
        self: &Arc<Self>,
        prompt: Option<&Prompt>,
        max_waiting: usize,
        max_wait: Duration,
    ) -> Result<Slot, Error> {
        self.take_as(Ask::default(), prompt, &[], max_waiting, max_wait)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn take_as(
        self: &Arc<Self>,
        ask: Ask,
        prompt: Option<&Prompt>,
        barred: &[usize],
        max_waiting: usize,
        max_wait: Duration,
    ) -> Result<Slot, Error> {
        self.take_at(None, ask, prompt, barred, max_waiting, max_wait)
            .await
    }

    /// [`Pool::take`] for `ask`'s key, which a fair queue
    /// ([`Pool::with_fair_queue`]) orders by. None of the backends in `barred`
    /// (never all of them) is taken: the request may not be sent there, which
    /// says nothing about them. If that came out on the way to the backend of
    /// its first slot, it waits at the `place` that it had: before all who came
    /// after it, and with a full queue too.
    pub(crate) async fn take_at(
        self: &Arc<Self>,
        place: Option<Place>,
        ask: Ask,
        prompt: Option<&Prompt>,
        barred: &[usize],
        max_waiting: usize,
        max_wait: Duration,
    ) -> Result<Slot, Error> {
        let (place, rx) = {
            let mut st = self.lock();
            let had = place;
            let place = had.unwrap_or(st.next_place);
            if had.is_none() {
                st.next_place.0 += 1;
            }
            // An engine set aside may have come back since the last
            // give-back: let the queue have it first.
            if self.serve_waiters(&mut st) {
                if let Some(backend) = self.pick(&mut st, prompt, barred) {
                    self.lift(&mut st, ask.key);
                    self.charge_start(&mut st, ask);
                    return Ok(self.slot(backend, Some(place)));
                }
            }
            if self.all_out(&st, barred) {
                return Err(self.no_engine(&st, barred));
            }
            let full = had.is_none() && st.waiters.len() >= max_waiting;
            if full && !self.make_room(&mut st, ask.key) {
                let slots = match barred {
                    [] => format!("{} slots busy", self.total_slots),
                    _ => format!("no slot free of the engines that {THIS_ONES}"),
                };
                return Err(Error::new(
                    ErrorKind::QueueFull,
                    format!(
                        "model \"{}\": {slots}, {} requests waiting (max_waiting {max_waiting})",
                        self.name,
                        st.waiters.len()
                    ),
                ));
            }
            let (tx, rx) = oneshot::channel();
            self.lift(&mut st, ask.key);
            let waiter = Waiter {
                place,
                tx,
                ask,
                barred: barred.to_vec(),
            };
            let at = match had {
                None => st.waiters.len(),
                Some(place) => st.waiters.partition_point(|w| w.place < place),
            };
            st.waiters.insert(at, waiter);
            (place, rx)
        };
        let mut wait = Waiting {
            pool: self,
            place,
            ask,
            rx: Some(rx),
        };
        let rx = wait.rx.as_mut().expect("set above");
        match giong::time::timeout(max_wait, rx).await {
            Ok(Ok(Handed::Slot(backend))) => {
                wait.rx = None;
                if let Some(p) = prompt {
                    self.lock().affinity.note(p, backend);
                }
                Ok(self.slot(backend, Some(place)))
            }
            Ok(Ok(Handed::GaveWay)) => {
                wait.rx = None;
                Err(Error::new(
                    ErrorKind::QueueFull,
                    format!(
                        "model \"{}\": {max_waiting} requests waiting (max_waiting), and this API key \
                         has more of them than any other: its newest gave way to a key with fewer \
                         (queue_order fair_by_key)",
                        self.name
                    ),
                ))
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
        if !st.waiters.is_empty() && !self.serve_waiters(&mut st) {
            return None;
        }
        let b = self.pick(&mut st, prompt, tried)?;
        Some(self.slot(b, None))
    }

    fn slot(self: &Arc<Self>, backend: usize, place: Option<Place>) -> Slot {
        Slot {
            pool: self.clone(),
            backend,
            outcome: None,
            place,
        }
    }

    /// `GIONG-E4402`, naming each engine that is not `barred` and when it is
    /// tried again; or `GIONG-E4419` when what each failed on was its API key.
    fn no_engine(&self, st: &State, barred: &[usize]) -> Error {
        let now = Instant::now();
        let all = self.urls.iter().zip(&st.health).enumerate();
        let failed = all.filter(|(b, _)| !barred.contains(b)).map(|(_, e)| e);
        let engines: Vec<String> = failed
            .clone()
            .map(|(url, h)| {
                let back = h
                    .out_until
                    .map_or(0, |t| t.saturating_duration_since(now).as_millis());
                if h.refused {
                    format!(
                        "{url} (refused the backend's API key, {} failures, tried again in \
                         {back} ms)",
                        h.fails
                    )
                } else {
                    format!("{url} ({} failures, tried again in {back} ms)", h.fails)
                }
            })
            .collect();
        let kind = if failed.clone().all(|(_, h)| h.refused) {
            ErrorKind::UpstreamKeyRefused
        } else {
            ErrorKind::NoHealthyEngine
        };
        let every = match barred {
            [] => "every engine".to_owned(),
            _ => format!("every engine that {THIS_ONES}"),
        };
        Error::new(
            kind,
            format!(
                "model \"{}\": {every} failed its last request: {}",
                self.name,
                engines.join(", ")
            ),
        )
    }

    fn give_back(self: &Arc<Self>, backend: usize, outcome: Option<Outcome>) {
        let mut st = self.lock();
        st.in_flight[backend] -= 1;
        let h = &mut st.health[backend];
        match outcome {
            Some(Outcome::Succeeded) => {
                // A watch still running ends at its next check.
                *h = Health {
                    watched: h.watched,
                    held: h.held,
                    ..Health::default()
                }
            }
            Some(Outcome::Failed | Outcome::Refused) => {
                h.loading = false;
                h.refused = outcome == Some(Outcome::Refused);
                h.fails = h.fails.saturating_add(1);
                let backoff = FIRST_BACKOFF
                    .saturating_mul(1 << (h.fails - 1).min(5))
                    .min(MAX_BACKOFF);
                h.out_until = Some(Instant::now() + backoff);
            }
            Some(Outcome::Loading(wait)) => {
                h.loading = true;
                h.out_until = Some(Instant::now() + wait);
            }
            None => {}
        }
        let watch = matches!(
            outcome,
            Some(Outcome::Failed | Outcome::Refused | Outcome::Loading(_))
        ) && !h.watched
            && !self.checks.is_empty();
        if watch {
            h.watched = true;
        }
        self.serve_waiters(&mut st);
        drop(st);
        if watch {
            let watch = watch_engine(Arc::downgrade(self), backend);
            let start = || giong::budget::outside(|| giong::spawn(watch));
            drop(self.grants.call(start));
        }
    }

    /// What the health check of `b` found: a ready engine comes back (one
    /// that had failed is tried by one request at a time first, as when its
    /// time is out), and the queue goes to it; a loading one stays out a
    /// second more; a down one counts as a failure only if it was loading.
    /// Whether to keep watching it.
    fn checked(&self, b: usize, probe: Probe) -> bool {
        let mut st = self.lock();
        let now = Instant::now();
        let h = &mut st.health[b];
        let keep = match probe {
            Probe::Ready => {
                h.loading = false;
                h.out_until = None;
                false
            }
            Probe::Loading => {
                h.loading = true;
                h.out_until = Some(h.out_until.map_or(now, |u| u.max(now)) + health::EVERY);
                true
            }
            Probe::Down => {
                if h.loading {
                    h.loading = false;
                    h.fails = h.fails.saturating_add(1);
                    h.out_until = Some(now + FIRST_BACKOFF);
                }
                // Back to the passive rule: when its time is out, one
                // request tries it; the watch ends once it has no failure.
                h.fails > 0
            }
        };
        if !keep {
            h.watched = false;
        }
        // Its time may be out, or it is back: the queue may have it.
        self.serve_waiters(&mut st);
        keep
    }

    /// Keeps requests off `b`, an engine the gateway starts itself, while
    /// it is not running; they wait in the queue for it.
    pub(crate) fn hold(&self, b: usize) {
        self.lock().health[b].held = true;
    }

    /// `b` runs: requests may go to it, the queue first.
    pub(crate) fn release(&self, b: usize) {
        let mut st = self.lock();
        let h = &mut st.health[b];
        *h = Health {
            watched: h.watched,
            ..Health::default()
        };
        self.serve_waiters(&mut st);
    }

    /// Requests in flight on `b`.
    pub(crate) fn in_flight_of(&self, b: usize) -> u32 {
        self.lock().in_flight[b]
    }

    /// Whether `b` is loading its model, for its status.
    pub(crate) fn loading(&self, b: usize) -> bool {
        self.lock().health[b].loading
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
            .map(|(&used, h)| {
                (
                    used,
                    h.held || h.out_until.is_some_and(|t| now < t),
                    h.fails,
                )
            })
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
    place: Place,
    ask: Ask,
    rx: Option<oneshot::Receiver<Handed>>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let Some(mut rx) = self.rx.take() else {
            return;
        };
        {
            let mut st = self.pool.lock();
            if let Some(i) = st.waiters.iter().position(|w| w.place == self.place) {
                st.waiters.remove(i);
                return;
            }
        }
        // Not in the queue: a slot was sent (or is being sent) to it, and
        // a fair queue charged its key for it.
        if let Ok(Handed::Slot(backend)) = rx.try_recv() {
            self.pool.refund(self.ask);
            self.pool.give_back(backend, None);
        }
    }
}

/// Asks the health URL of backend `b` once a second, while it is set aside
/// or loading, until it is ready or the pool is gone.
async fn watch_engine(pool: std::sync::Weak<Pool>, b: usize) {
    loop {
        giong::time::sleep(health::EVERY).await;
        let Some(check) = pool.upgrade().map(|p| p.checks[b].clone()) else {
            return;
        };
        let probe = check.probe().await;
        let Some(pool) = pool.upgrade() else {
            return;
        };
        if !pool.checked(b, probe) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::BLOCK;
    use std::cell::RefCell;
    use std::future::Future;
    use std::rc::Rc;
    use std::task::{Context, Poll};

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

    /// The keys in the order a pool of one slot served them: a key that
    /// queued 5 requests, then one that queued 2, all of 100 tokens.
    fn served_order(fair: bool) -> Vec<usize> {
        giong::block_on(async {
            let mut p = Pool::new(
                "m".into(),
                vec!["http://e0".into()],
                vec![1],
                Policy::LeastLoaded,
            );
            if fair {
                p = p.with_fair_queue(2);
            }
            let p = Arc::new(p);
            let ask = |key| Ask { key, tokens: 100 };
            let first = p.take_as(ask(0), None, &[], 16, LONG).await.unwrap();
            let order = Rc::new(RefCell::new(Vec::new()));
            let mut waiters = Vec::new();
            for key in [0, 0, 0, 0, 0, 1, 1] {
                let (p, order) = (p.clone(), order.clone());
                waiters.push(giong::spawn(async move {
                    let slot = p.take_as(ask(key), None, &[], 16, LONG).await.unwrap();
                    order.borrow_mut().push(key);
                    drop(slot);
                }));
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(p.waiting(), 7);
            drop(first);
            for w in waiters {
                w.await.unwrap();
            }
            let order = order.borrow().clone();
            order
        })
    }

    #[test]
    fn a_waiter_is_in_nobody_s_way_to_a_slot_that_it_may_not_have() {
        giong::block_on(async {
            let p = pool(&[1, 1]);
            let second = |max_wait| p.take_as(Ask::default(), None, &[0], 1, max_wait);
            let taken = second(LONG).await.unwrap();
            assert_eq!(taken.backend(), 1);
            // It waits for the second engine, and nobody else may wait.
            let mut waiter = std::pin::pin!(second(LONG));
            let waits = |cx: &mut Context<'_>| Poll::Ready(waiter.as_mut().poll(cx).is_pending());
            assert!(std::future::poll_fn(waits).await);
            assert_eq!(p.waiting(), 1);
            let error = second(LONG).await.err().unwrap();
            assert_eq!(error.kind(), ErrorKind::QueueFull);
            assert!(!error.to_string().contains("slots busy"), "{error}");
            // The first is open to who may have it, at once and as a retry.
            for _ in 0..2 {
                assert_eq!(p.take(None, 1, LONG).await.unwrap().backend(), 0);
                assert_eq!(p.try_take(None, &[1]).unwrap().backend(), 0);
            }
            drop(taken);
            let mut taken = waiter.await.unwrap();
            assert_eq!(taken.backend(), 1);
            // Not every engine failed when it does.
            taken.failed();
            drop(taken);
            let error = second(LONG).await.err().unwrap();
            assert_eq!(error.kind(), ErrorKind::NoHealthyEngine);
            assert!(
                !error.to_string().contains("every engine failed"),
                "{error}"
            );
        });
    }

    /// One whose first slot was of a backend that it may not go to waits before
    /// all who came later, and is not turned away by those who wait.
    #[test]
    fn a_request_that_goes_on_to_another_backend_keeps_its_place() {
        giong::block_on(async {
            let p = pool(&[1, 1]);
            let (first, second) = (p.take(None, 1, LONG).await, p.take(None, 1, LONG).await);
            let (first, second) = (first.unwrap(), second.unwrap());
            let mut later = std::pin::pin!(p.take_as(Ask::default(), None, &[0], 1, LONG));
            let waits = |cx: &mut Context<'_>| Poll::Ready(later.as_mut().poll(cx).is_pending());
            assert!(std::future::poll_fn(waits).await);
            let place = first.place();
            drop(first);
            let mut again = std::pin::pin!(p.take_at(place, Ask::default(), None, &[0], 1, LONG));
            let waits = |cx: &mut Context<'_>| Poll::Ready(again.as_mut().poll(cx).is_pending());
            assert!(std::future::poll_fn(waits).await);
            assert_eq!(p.waiting(), 2);
            drop(second);
            let again = again.await.unwrap();
            assert_eq!(p.waiting(), 1);
            drop(again);
            assert_eq!(later.await.unwrap().backend(), 1);
        });
    }

    #[test]
    fn a_fair_queue_lets_a_quiet_key_in_between_a_busy_one() {
        assert_eq!(served_order(false), [0, 0, 0, 0, 0, 1, 1]);
        // The second key starts level with the first (no credit for having
        // been quiet), then each goes in turn while both wait.
        assert_eq!(served_order(true), [0, 1, 0, 1, 0, 0, 0]);
    }

    fn fair_pool(keys: usize) -> Arc<Pool> {
        Arc::new(
            Pool::new(
                "m".into(),
                vec!["http://e0".into()],
                vec![1],
                Policy::LeastLoaded,
            )
            .with_fair_queue(keys),
        )
    }

    #[test]
    fn a_fair_queue_sets_a_key_s_charge_right_from_the_usage() {
        let p = fair_pool(2);
        let ask = Ask {
            key: 1,
            tokens: 100,
        };
        giong::block_on(async {
            // The estimate, when the request gets its slot.
            let slot = p.take_as(ask, None, &[], 4, LONG).await.unwrap();
            assert_eq!(p.lock().served, vec![0, 100]);
            // 120 prompt tokens where 100 were charged, 10 answer tokens
            // counting twice.
            p.settle(ask, 120, 10);
            assert_eq!(p.lock().served, vec![0, 140]);
            drop(slot);
            // An estimate that was too high is given back: 30 prompt
            // tokens where 100 were charged.
            let slot = p.take_as(ask, None, &[], 4, LONG).await.unwrap();
            p.settle(ask, 30, 10);
            assert_eq!(p.lock().served, vec![0, 190]);
            drop(slot);
            // A request that came to no answer is charged nothing.
            let slot = p.take_as(ask, None, &[], 4, LONG).await.unwrap();
            p.refund(ask);
            assert_eq!(p.lock().served, vec![0, 190]);
            drop(slot);
        });
        // A pool that is not fair keeps no count.
        let q = pool(&[1]);
        q.settle(ask, 120, 10);
        q.refund(ask);
        assert!(q.lock().served.is_empty());
    }

    #[test]
    fn a_request_is_charged_its_prompt_once_however_often_it_takes_a_slot() {
        giong::block_on(async {
            let p = fair_pool(2);
            let ask = Ask {
                key: 0,
                tokens: 100,
            };
            // Its engine was loading: the slot goes back, and the request
            // asks again.
            let mut slot = p.take_as(ask, None, &[], 4, LONG).await.unwrap();
            slot.loading(Duration::from_millis(1));
            drop(slot);
            giong::time::sleep(Duration::from_millis(5)).await;
            let slot = p.take_as(ask.again(), None, &[], 4, LONG).await.unwrap();
            assert_eq!(p.lock().served, vec![100, 0]);

            // A waiter handed a slot it never takes (its request was
            // dropped) is not charged for it.
            let other = Ask {
                key: 1,
                tokens: 100,
            };
            let mut waiting = Box::pin(p.take_as(other, None, &[], 4, LONG));
            assert!(giong::time::timeout(Duration::from_millis(5), &mut waiting)
                .await
                .is_err());
            assert_eq!(p.waiting(), 1);
            // The slot is sent to the waiter, which is dropped unpolled.
            drop(slot);
            assert_eq!(p.lock().served[1], 200, "charged when the slot is sent");
            drop(waiting);
            // Level with key 0 when it began to wait (100), and no more.
            assert_eq!(p.lock().served, vec![100, 100]);
            assert_eq!(p.in_flight(), vec![0]);
        });
    }

    #[test]
    fn a_full_fair_queue_is_shared_between_the_keys_that_wait() {
        giong::block_on(async {
            let p = fair_pool(2);
            let ask = |key| Ask { key, tokens: 100 };
            let holds = p.take_as(ask(0), None, &[], 2, LONG).await.unwrap();
            let order = Rc::new(RefCell::new(Vec::new()));
            let mut busy = Vec::new();
            for n in 0..2 {
                let (p, order) = (p.clone(), order.clone());
                busy.push(giong::spawn(async move {
                    let got = p.take_as(ask(0), None, &[], 2, LONG).await;
                    if got.is_ok() {
                        order.borrow_mut().push((0, n));
                    }
                    got.map(drop).map_err(|e| e.kind())
                }));
                giong::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(p.waiting(), 2);
            // The queue is full of key 0's requests. Another of key 0 is
            // refused; key 1's first takes the place of key 0's newest.
            let full = p.take_as(ask(0), None, &[], 2, LONG).await.err().unwrap();
            assert_eq!(full.kind(), ErrorKind::QueueFull);
            let quiet = {
                let (p, order) = (p.clone(), order.clone());
                giong::spawn(async move {
                    let got = p.take_as(ask(1), None, &[], 2, LONG).await;
                    order.borrow_mut().push((1, 0));
                    got.map(drop).map_err(|e| e.kind())
                })
            };
            giong::time::sleep(Duration::from_millis(5)).await;
            assert_eq!(p.waiting(), 2);
            // Each key has one waiting now: a second of key 1 would not
            // leave it with fewer than key 0, so it is the one refused.
            let full = p.take_as(ask(1), None, &[], 2, LONG).await.err().unwrap();
            assert_eq!(full.kind(), ErrorKind::QueueFull);
            assert_eq!(p.waiting(), 2);
            drop(holds);
            assert_eq!(busy.remove(0).await.unwrap(), Ok(()));
            assert_eq!(busy.remove(0).await.unwrap(), Err(ErrorKind::QueueFull));
            assert_eq!(quiet.await.unwrap(), Ok(()));
            assert_eq!(*order.borrow(), [(0, 0), (1, 0)]);
            // The request that gave way was charged nothing.
            assert_eq!(p.lock().served, vec![200, 200]);

            // First come, first served, a full queue refuses whoever
            // arrives.
            let p = pool(&[1]);
            let _holds = p.take_as(ask(0), None, &[], 1, LONG).await.unwrap();
            let p2 = p.clone();
            let waits = giong::spawn(async move {
                p2.take_as(ask(0), None, &[], 1, Duration::from_millis(50))
                    .await
                    .err()
            });
            giong::time::sleep(Duration::from_millis(5)).await;
            let full = p.take_as(ask(1), None, &[], 1, LONG).await.err().unwrap();
            assert_eq!(full.kind(), ErrorKind::QueueFull);
            assert_eq!(
                waits.await.unwrap().unwrap().kind(),
                ErrorKind::QueueTimeout
            );
        });
    }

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

    #[test]
    fn a_loading_engine_is_waited_for_not_failed() {
        giong::block_on(async {
            let p = pool(&[1]);
            let mut a = p.take(None, 4, LONG).await.unwrap();
            a.loading(Duration::from_secs(5));
            drop(a);
            // Set aside, but not failing: a request waits for it rather
            // than get E4402.
            assert_eq!(p.backends()[0], (0, true, 0));
            assert!(p.loading(0));
            let p2 = p.clone();
            let waiter = giong::spawn(async move { p2.take(None, 4, LONG).await });
            giong::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(p.waiting(), 1);
            // Still loading: it stays out, and the request waits on.
            assert!(p.checked(0, Probe::Loading));
            assert_eq!(p.waiting(), 1);
            // Ready: back at once, and the waiting request gets it, long
            // before the five seconds.
            assert!(!p.checked(0, Probe::Ready));
            let s = waiter.await.unwrap().unwrap();
            assert_eq!(s.backend(), 0);
            assert!(!p.loading(0));
            drop(s);
            assert_eq!(p.backends()[0], (0, false, 0));
        });
    }

    #[test]
    fn a_check_brings_a_failed_engine_back_early_one_request_first() {
        giong::block_on(async {
            let p = pool(&[2]);
            for _ in 0..4 {
                let mut a = p.take(None, 4, LONG).await.unwrap();
                a.failed();
                drop(a);
                giong::time::sleep(Duration::ZERO).await;
                // Out for 1, 2, 4, 8 s: bring it back by hand each time
                // but the last, as a check that found it ready would.
                if p.backends()[0].2 < 4 {
                    assert!(!p.checked(0, Probe::Ready));
                }
            }
            assert_eq!(p.backends()[0], (0, true, 4));
            assert_eq!(
                p.take(None, 4, LONG).await.err().unwrap().kind(),
                ErrorKind::NoHealthyEngine
            );
            // Down: no change, keep watching.
            assert!(p.checked(0, Probe::Down));
            assert_eq!(p.backends()[0], (0, true, 4));
            // Ready: in again at once, for one request at a time until one
            // succeeds.
            assert!(!p.checked(0, Probe::Ready));
            let mut s = p.take(None, 4, LONG).await.unwrap();
            assert!(p.try_take(None, &[]).is_none());
            s.succeeded();
            drop(s);
            assert_eq!(p.backends()[0], (0, false, 0));
            let two: Vec<_> = (0..2).map(|_| p.try_take(None, &[]).unwrap()).collect();
            drop(two);
        });
    }

    #[test]
    fn an_engine_that_goes_down_while_loading_counts_as_failing() {
        giong::block_on(async {
            let p = pool(&[1]);
            let mut a = p.take(None, 4, LONG).await.unwrap();
            a.loading(Duration::from_secs(5));
            drop(a);
            assert!(p.checked(0, Probe::Down));
            assert!(!p.loading(0));
            assert_eq!(p.backends()[0], (0, true, 1));
            assert_eq!(
                p.take(None, 4, LONG).await.err().unwrap().kind(),
                ErrorKind::NoHealthyEngine
            );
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
        for (policy, fair) in [
            (Policy::LeastLoaded, false),
            (Policy::PrefixAffinity, false),
            (Policy::LeastLoaded, true),
        ] {
            let mut p = Pool::new("m".into(), vec!["u".into()], vec![4096], policy);
            if fair {
                p = p.with_fair_queue(8);
            }
            let p = Arc::new(p);
            let ask = Ask {
                key: 3,
                tokens: 8_500,
            };
            let n = 50_000;
            giong::block_on(async {
                let start = std::time::Instant::now();
                for _ in 0..n {
                    let prompt = p.prompt(std::hint::black_box(&text), &span);
                    let s = p
                        .take_as(ask, prompt.as_ref(), &[], 1, Duration::from_secs(1))
                        .await
                        .unwrap();
                    p.settle(ask, 8_600, 40);
                    drop(s);
                }
                let order = if fair { ", fair by key" } else { "" };
                println!("{policy:?}{order}: {:?} per take", start.elapsed() / n);
            });
        }
    }
}
