//! The pods of an inference pool and the choice of one for a request.
//!
//! The choice is the gateway's own routing ([`crate::route`]) over pods
//! that come and go: a request goes to the pod that was sent the longest
//! known start of its prompt, whose prompt cache still holds it; a prompt
//! seen for the first time goes by rendezvous hashing of its first block,
//! so that prompts with one start meet on one pod and a pod that leaves
//! moves only its own; and a pod that would have more than 1.25 times its
//! share of the requests in flight is passed over (consistent hashing with
//! bounded loads). With a limit of requests per pod, a request that finds
//! every pod at the limit waits for the first one that comes free.
//!
//! The state is behind one `std::sync::Mutex`, held for a few instructions
//! and never across an `.await`: every worker's streams share it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use giong::sync::Notify;

use crate::route::{self, Affinity, Prompt};

/// How many endpoints a request is given at most: the one picked and the
/// ones the proxy tries after it, in order, when it retries.
const ENDPOINTS: usize = 3;

/// What the key of an identity is hashed after ([`Pods::agree_by`]).
const AGREED: u64 = 0x6769_6f6e_6765_7070;

/// The pods of the pool that are ready, and the requests each has.
pub(crate) struct Pods {
    state: Mutex<State>,
    /// Keys the prompt hashes: a random number until the pool is read,
    /// then one made of the pool's own identity ([`Pods::agree_by`]).
    key: AtomicU64,
    /// Requests a pod takes at once; `None` for no limit of its own.
    limit: Option<u32>,
    /// How long a request waits for a pod under the limit.
    max_wait: Duration,
    /// Wakes the waiting requests when a pod comes under the limit: every
    /// one of them, since only a request knows whether it may go to that
    /// pod (the proxy's subset), and the one that has waited longest may
    /// not.
    freed: Notify,
}

struct State {
    /// The ready pods, in the order the pool's watcher gave them.
    pods: Vec<Pod>,
    /// Which pod was sent each block of a prompt, by the pod's `id`.
    affinity: Affinity,
    /// The next pod's `id`. An address that leaves and comes back is a new
    /// pod with an empty cache, so it gets a new one.
    next_id: u32,
    /// Whether the pool's pods were read at least once.
    synced: bool,
}

struct Pod {
    /// `ip:port`, as the proxy takes it.
    address: String,
    ip_len: usize,
    id: u32,
    /// The address hashed, for the pod's rank in a prompt's own order.
    rank: usize,
    in_flight: u32,
}

impl Pod {
    fn ip(&self) -> &str {
        &self.address[..self.ip_len]
    }
}

/// Why no pod was picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The pool has no ready pod, or none among those the proxy allows.
    NoEndpoint,
    /// Every pod stayed at its limit for as long as a request waits.
    Full,
}

/// What the proxy allows a request to be sent to: `ip:port`, or an `ip`
/// alone for every port of it.
pub(crate) type Subset = [String];

/// A request's place on the pod picked for it, given back when dropped.
pub(crate) struct Held {
    pods: Arc<Pods>,
    id: u32,
    /// The endpoints for the proxy, the picked one first, separated by
    /// commas.
    pub(crate) endpoints: String,
}

impl Held {
    /// The pod picked, `ip:port`.
    pub(crate) fn picked(&self) -> &str {
        self.endpoints.split(',').next().unwrap_or("")
    }

    /// Notes that `address` answered the request, when it was not the pod
    /// picked: the request's place moves to it, so that the pods' loads
    /// stay what they are.
    pub(crate) fn served_by(&mut self, address: &str) {
        if address == self.picked() {
            return;
        }
        let mut st = self.pods.lock();
        let Some(to) = st.pods.iter().position(|p| p.address == address) else {
            return;
        };
        let to_id = st.pods[to].id;
        st.pods[to].in_flight += 1;
        if let Some(from) = st.pods.iter_mut().find(|p| p.id == self.id) {
            from.in_flight = from.in_flight.saturating_sub(1);
        }
        self.id = to_id;
        drop(st);
        self.pods.freed.notify_waiters();
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut st = self.pods.lock();
        if let Some(pod) = st.pods.iter_mut().find(|p| p.id == self.id) {
            pod.in_flight = pod.in_flight.saturating_sub(1);
        }
        drop(st);
        self.pods.freed.notify_waiters();
    }
}

impl Pods {
    /// No pods yet. `limit` is how many requests a pod takes at once
    /// (`None`: as many as come), `max_wait` how long a request waits for
    /// a pod under the limit.
    pub(crate) fn new(limit: Option<u32>, max_wait: Duration) -> Arc<Pods> {
        Arc::new(Pods {
            state: Mutex::new(State {
                pods: Vec::new(),
                affinity: Affinity::default(),
                next_id: 0,
                synced: false,
            }),
            key: AtomicU64::new(route::random_key()),
            limit,
            max_wait,
            freed: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while the lock is held leaves counts that still add up.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The pool's ready pods are now `addresses` (`ip`, `port`). A pod that
    /// stays keeps its requests and what is known of its cache.
    pub(crate) fn set(&self, addresses: &[(String, u16)]) {
        let mut st = self.lock();
        let mut old: HashMap<String, Pod> = std::mem::take(&mut st.pods)
            .into_iter()
            .map(|p| (p.address.clone(), p))
            .collect();
        for (ip, port) in addresses {
            let address = join(ip, *port);
            if st.pods.iter().any(|p| p.address == address) {
                continue;
            }
            let pod = old.remove(&address).unwrap_or_else(|| {
                let id = st.next_id;
                st.next_id = st.next_id.wrapping_add(1);
                Pod {
                    rank: route::chain(0, address.as_bytes()) as usize,
                    ip_len: address.len() - port.to_string().len() - 1,
                    address,
                    id,
                    in_flight: 0,
                }
            });
            st.pods.push(pod);
        }
        st.synced = true;
        drop(st);
        // A new pod may be under the limit.
        self.freed.notify_waiters();
    }

    /// Has every picker of one pool order the pods the same way for a
    /// prompt, with nothing said between them: the key of the prompt
    /// hashes is made of `identity`, the pool's own (its UID). A proxy
    /// sends each request to any replica of the picker, and the turns of
    /// a conversation would otherwise go where each replica's own random
    /// order puts them.
    ///
    /// What was learned under another key is forgotten: its hashes mean
    /// nothing under this one.
    pub(crate) fn agree_by(&self, identity: &str) {
        let key = route::chain(AGREED, identity.as_bytes());
        let mut st = self.lock();
        if self.key.swap(key, Ordering::Relaxed) != key {
            st.affinity = Affinity::default();
        }
    }

    /// The pool can no longer be read: it has no pods, and a request is
    /// told so until [`set`](Self::set) gives it pods again.
    pub(crate) fn clear(&self) {
        let mut st = self.lock();
        st.pods.clear();
        st.synced = false;
    }

    /// Whether the pool's pods were read at least once.
    pub(crate) fn synced(&self) -> bool {
        self.lock().synced
    }

    /// Each ready pod's address and requests in flight.
    #[cfg(any(test, fuzzing))]
    pub(crate) fn loads(&self) -> Vec<(String, u32)> {
        let st = self.lock();
        st.pods
            .iter()
            .map(|p| (p.address.clone(), p.in_flight))
            .collect()
    }

    /// The request's prompt as the routing sees it: the bytes at `spans`
    /// of `body`.
    pub(crate) fn prompt(&self, body: &[u8], spans: &[Option<std::ops::Range<usize>>]) -> Prompt {
        Prompt::new(self.key.load(Ordering::Relaxed), body, spans)
    }

    /// Picks a pod for a request with `prompt`, among `subset` when the
    /// proxy gave one, and takes a place on it; waits, at most `max_wait`,
    /// while every pod it may go to is at the limit.
    ///
    /// Cancel safe: a request dropped while it waits holds nothing.
    pub(crate) async fn pick(
        self: &Arc<Self>,
        prompt: Option<&Prompt>,
        subset: Option<&Subset>,
    ) -> Result<Held, Refused> {
        let wait = async {
            loop {
                // Asked for before the try, so that a place freed between
                // the try and the wait is not missed.
                let freed = self.freed.notified();
                match self.try_pick(prompt, subset) {
                    Err(Refused::Full) => freed.await,
                    done => return done,
                }
            }
        };
        match giong::time::timeout(self.max_wait, wait).await {
            Ok(done) => done,
            Err(_) => Err(Refused::Full),
        }
    }

    /// [`pick`](Self::pick) without the wait.
    pub(crate) fn try_pick(
        self: &Arc<Self>,
        prompt: Option<&Prompt>,
        subset: Option<&Subset>,
    ) -> Result<Held, Refused> {
        let mut st = self.lock();
        let allowed: Vec<usize> = (0..st.pods.len())
            .filter(|&i| subset.map_or(true, |s| allows(s, &st.pods[i])))
            .collect();
        if allowed.is_empty() {
            return Err(Refused::NoEndpoint);
        }
        let total: u64 = allowed
            .iter()
            .map(|&i| u64::from(st.pods[i].in_flight))
            .sum();
        // One more request keeps the pod within 1.25 times its share,
        // rounded up, so that a lone request may go anywhere.
        let share = (5 * (total + 1)).div_ceil(4 * allowed.len() as u64);
        let open = |st: &State, i: usize| self.limit.map_or(true, |l| st.pods[i].in_flight < l);
        let fits = |st: &State, i: usize| open(st, i) && u64::from(st.pods[i].in_flight) < share;

        // The allowed pods in the prompt's own order.
        let mut order = allowed.clone();
        if let Some(key) = prompt.and_then(Prompt::first) {
            order.sort_by_key(|&i| std::cmp::Reverse(route::rank(key, st.pods[i].rank)));
        } else {
            order.sort_by_key(|&i| st.pods[i].in_flight);
        }
        // The pod that read the longest known start of the prompt.
        let known = prompt
            .and_then(|p| st.affinity.find(p))
            .and_then(|(id, _)| {
                allowed
                    .iter()
                    .copied()
                    .find(|&i| st.pods[i].id as usize == id)
            })
            .filter(|&i| fits(&st, i));
        let picked = known
            .or_else(|| order.iter().copied().find(|&i| fits(&st, i)))
            .or_else(|| {
                // Every pod is over its share: the least loaded one that
                // is still under the limit.
                allowed
                    .iter()
                    .copied()
                    .filter(|&i| open(&st, i))
                    .min_by_key(|&i| st.pods[i].in_flight)
            })
            .ok_or(Refused::Full)?;

        st.pods[picked].in_flight += 1;
        let id = st.pods[picked].id;
        if let Some(p) = prompt {
            st.affinity.note(p, id as usize);
        }
        let mut endpoints = st.pods[picked].address.clone();
        for &i in order.iter().filter(|&&i| i != picked).take(ENDPOINTS - 1) {
            endpoints.push(',');
            endpoints.push_str(&st.pods[i].address);
        }
        Ok(Held {
            pods: self.clone(),
            id,
            endpoints,
        })
    }
}

/// `ip:port`, an IPv6 address in brackets.
pub(crate) fn join(ip: &str, port: u16) -> String {
    if ip.contains(':') {
        format!("[{ip}]:{port}")
    } else {
        format!("{ip}:{port}")
    }
}

/// Whether the proxy's `subset` has `pod`: its `ip:port`, or its `ip`
/// alone.
fn allows(subset: &Subset, pod: &Pod) -> bool {
    let bare = pod.ip().trim_start_matches('[').trim_end_matches(']');
    subset
        .iter()
        .any(|s| *s == pod.address || s == bare || s == pod.ip())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::BLOCK;

    fn pods(n: usize, limit: Option<u32>) -> Arc<Pods> {
        let pods = Pods::new(limit, Duration::from_millis(200));
        pods.set(&addresses(n));
        pods
    }

    fn addresses(n: usize) -> Vec<(String, u16)> {
        (0..n)
            .map(|i| (format!("10.0.0.{}", i + 1), 8000))
            .collect()
    }

    fn prompt(pods: &Pods, text: &str) -> Prompt {
        pods.prompt(text.as_bytes(), &[Some(0..text.len())])
    }

    fn run<F: std::future::Future<Output = ()> + 'static>(f: F) {
        giong::Builder::new().workers(1).block_on(f).unwrap();
    }

    #[test]
    fn a_conversation_stays_on_the_pod_that_read_it() {
        let pods = pods(4, None);
        let turn1 = "a".repeat(BLOCK * 3);
        let turn2 = format!("{turn1}{}", "b".repeat(BLOCK * 2));
        let first = pods.try_pick(Some(&prompt(&pods, &turn1)), None).unwrap();
        let home = first.picked().to_owned();
        drop(first);
        for _ in 0..3 {
            let next = pods.try_pick(Some(&prompt(&pods, &turn2)), None).unwrap();
            assert_eq!(next.picked(), home);
        }
        // The endpoints after the first are other pods, for a retry.
        let held = pods.try_pick(Some(&prompt(&pods, &turn2)), None).unwrap();
        let all: Vec<&str> = held.endpoints.split(',').collect();
        assert_eq!(all.len(), ENDPOINTS);
        assert_eq!(all[0], home);
        assert!(all[1] != home && all[2] != home && all[1] != all[2]);
    }

    /// Two replicas of the picker, each with its own pods' order and its
    /// own memory: once they know the pool, a prompt goes to one pod from
    /// both. Before that, each has its own random order.
    #[test]
    fn replicas_that_know_the_pool_put_a_prompt_on_the_same_pod() {
        let (a, b) = (pods(4, None), pods(4, None));
        // The other replica read the pods in another order.
        let mut reversed = addresses(4);
        reversed.reverse();
        b.set(&reversed);
        let home = |pods: &Arc<Pods>, text: &str| {
            let held = pods.try_pick(Some(&prompt(pods, text)), None).unwrap();
            held.picked().to_owned()
        };
        let texts: Vec<String> = (0..60)
            .map(|n| format!("{n:04}{}", "x".repeat(BLOCK * 2)))
            .collect();
        let same = |a: &Arc<Pods>, b: &Arc<Pods>| {
            texts.iter().filter(|t| home(a, t) == home(b, t)).count()
        };
        assert!(
            same(&a, &b) < 40,
            "two random orders agree on about a quarter"
        );
        a.agree_by("0b3f726d-b05d-55d0-8a79-b74759e99b99");
        b.agree_by("0b3f726d-b05d-55d0-8a79-b74759e99b99");
        assert_eq!(same(&a, &b), 60);
        // And a turn that goes on from one replica's to the other.
        let turn2 = format!("{}{}", texts[7], "y".repeat(BLOCK * 3));
        assert_eq!(home(&b, &turn2), home(&a, &texts[7]));
        // Another pool: another order.
        b.agree_by("another-pool");
        assert!(same(&a, &b) < 40);
    }

    #[test]
    fn prompts_with_one_start_meet_and_a_pod_that_leaves_moves_only_its_own() {
        let pods = pods(4, None);
        let mut homes = Vec::new();
        for n in 0..40 {
            // Each prompt its own first block; nothing in flight between.
            let text = format!("{n:04}{}", "x".repeat(BLOCK * 2));
            let held = pods.try_pick(Some(&prompt(&pods, &text)), None).unwrap();
            homes.push((text, held.picked().to_owned()));
        }
        let used: std::collections::HashSet<&str> = homes.iter().map(|(_, h)| h.as_str()).collect();
        assert!(used.len() >= 3, "40 prompts spread over the pods: {used:?}");

        // A pod leaves. A new process's table knows nothing, so the test
        // asks the hashing alone: forget what was noted.
        let gone = "10.0.0.2:8000";
        let left: Vec<(String, u16)> = addresses(4)
            .into_iter()
            .filter(|(ip, _)| ip != "10.0.0.2")
            .collect();
        pods.set(&left);
        pods.lock().affinity = Affinity::default();
        for (text, home) in &homes {
            let held = pods.try_pick(Some(&prompt(&pods, text)), None).unwrap();
            if home != gone {
                assert_eq!(held.picked(), home, "a prompt of a pod that stayed moved");
            } else {
                assert_ne!(held.picked(), gone);
            }
        }
    }

    #[test]
    fn a_pod_over_its_share_is_passed_over() {
        let pods = pods(4, None);
        let text = "s".repeat(BLOCK * 2);
        let mut held = Vec::new();
        for _ in 0..40 {
            held.push(pods.try_pick(Some(&prompt(&pods, &text)), None).unwrap());
        }
        // One prompt, 40 requests in flight: no pod has more than 1.25
        // times its share (10), rounded up.
        let loads = pods.loads();
        assert_eq!(loads.iter().map(|(_, n)| n).sum::<u32>(), 40);
        for (pod, n) in &loads {
            assert!(*n <= 13, "{pod} has {n} of 40: {loads:?}");
        }
        drop(held);
        assert!(pods.loads().iter().all(|(_, n)| *n == 0));
    }

    #[test]
    fn the_proxys_subset_is_all_a_request_may_get() {
        let pods = pods(4, None);
        let text = "q".repeat(BLOCK);
        let only = vec!["10.0.0.3:8000".to_owned(), "10.0.0.4".to_owned()];
        let mut in_flight = Vec::new();
        for _ in 0..10 {
            let held = pods
                .try_pick(Some(&prompt(&pods, &text)), Some(&only))
                .unwrap();
            for e in held.endpoints.split(',') {
                assert!(e == "10.0.0.3:8000" || e == "10.0.0.4:8000", "{e}");
            }
            in_flight.push(held);
        }
        // Another port of a listed address is not that endpoint.
        let other = vec!["10.0.0.3:9000".to_owned()];
        assert_eq!(
            pods.try_pick(None, Some(&other)).err(),
            Some(Refused::NoEndpoint)
        );
        assert_eq!(
            pods.try_pick(None, Some(&[])).err(),
            Some(Refused::NoEndpoint)
        );
        // No pods at all.
        let none = Pods::new(None, Duration::from_millis(10));
        assert!(!none.synced());
        assert_eq!(none.try_pick(None, None).err(), Some(Refused::NoEndpoint));
        none.set(&[]);
        assert!(none.synced());
    }

    #[test]
    fn a_request_without_a_prompt_goes_to_the_least_loaded_pod() {
        let pods = pods(3, None);
        let a = pods.try_pick(None, None).unwrap();
        let b = pods.try_pick(None, None).unwrap();
        let c = pods.try_pick(None, None).unwrap();
        let mut got = vec![
            a.picked().to_owned(),
            b.picked().to_owned(),
            c.picked().to_owned(),
        ];
        got.sort();
        assert_eq!(got, ["10.0.0.1:8000", "10.0.0.2:8000", "10.0.0.3:8000"]);
    }

    #[test]
    fn a_pod_that_stays_keeps_its_requests_and_one_that_returns_is_new() {
        let pods = pods(2, None);
        let text = "k".repeat(BLOCK * 2);
        let held = pods.try_pick(Some(&prompt(&pods, &text)), None).unwrap();
        let home = held.picked().to_owned();
        pods.set(&addresses(3));
        assert_eq!(
            pods.loads().iter().find(|(a, _)| *a == home).unwrap().1,
            1,
            "the pod kept its request"
        );
        // The pod leaves with a request in flight: giving it back later
        // does nothing wrong.
        let others: Vec<(String, u16)> = addresses(3)
            .into_iter()
            .filter(|(ip, port)| join(ip, *port) != home)
            .collect();
        pods.set(&others);
        drop(held);
        assert!(pods.loads().iter().all(|(_, n)| *n == 0));
        // Back again, it is a pod with an empty cache: the prompt goes by
        // its hash, as on any pod set, and the count starts at 0.
        pods.set(&addresses(3));
        let again = pods.try_pick(Some(&prompt(&pods, &text)), None).unwrap();
        assert_eq!(pods.loads().iter().map(|(_, n)| n).sum::<u32>(), 1);
        drop(again);
    }

    #[test]
    fn the_pod_that_answered_gets_the_request() {
        let pods = pods(3, None);
        let mut held = pods.try_pick(None, None).unwrap();
        let second = held.endpoints.split(',').nth(1).unwrap().to_owned();
        held.served_by(&second);
        let loads = pods.loads();
        assert_eq!(loads.iter().find(|(a, _)| *a == second).unwrap().1, 1);
        assert_eq!(loads.iter().map(|(_, n)| n).sum::<u32>(), 1);
        held.served_by("10.9.9.9:1"); // not a pod of the pool: ignored
        drop(held);
        assert!(pods.loads().iter().all(|(_, n)| *n == 0));
    }

    #[test]
    fn at_the_limit_a_request_waits_for_a_place_or_is_refused() {
        run(async {
            let pods = pods(2, Some(1));
            let a = pods.pick(None, None).await.unwrap();
            let b = pods.pick(None, None).await.unwrap();
            assert_eq!(pods.try_pick(None, None).err(), Some(Refused::Full));
            // Nothing comes free within max_wait.
            let start = std::time::Instant::now();
            assert_eq!(pods.pick(None, None).await.err(), Some(Refused::Full));
            assert!(start.elapsed() >= Duration::from_millis(150));
            // A place freed while a request waits goes to it.
            let freed = a.picked().to_owned();
            let waiting = {
                let pods = pods.clone();
                giong::spawn(
                    async move { pods.pick(None, None).await.map(|h| h.picked().to_owned()) },
                )
            };
            giong::time::sleep(Duration::from_millis(20)).await;
            drop(a);
            assert_eq!(waiting.await.unwrap(), Ok(freed));
            drop(b);
        });
    }

    #[test]
    fn a_freed_place_goes_to_a_request_that_may_use_it() {
        run(async {
            // Far longer than the test takes: a request that is passed
            // over waits this out.
            let pods = Pods::new(Some(1), Duration::from_secs(8));
            pods.set(&addresses(2));
            let (a, b) = ("10.0.0.1:8000".to_owned(), "10.0.0.2:8000".to_owned());
            let on_a = pods
                .pick(None, Some(std::slice::from_ref(&a)))
                .await
                .unwrap();
            let mut on_b = pods
                .pick(None, Some(std::slice::from_ref(&b)))
                .await
                .unwrap();
            let waiter = |subset: Option<Vec<String>>| {
                let pods = pods.clone();
                giong::spawn(async move { pods.pick(None, subset.as_deref()).await })
            };
            // The request that has waited longest may go to pod a only;
            // the one after it anywhere.
            let only_a = waiter(Some(vec![a.clone()]));
            giong::time::sleep(Duration::from_millis(20)).await;
            let anywhere = waiter(None);
            giong::time::sleep(Duration::from_millis(20)).await;

            // Pod b's place comes free: the first cannot use it, the
            // second gets it, at once.
            let start = std::time::Instant::now();
            drop(on_b);
            on_b = anywhere.await.unwrap().unwrap();
            assert_eq!(on_b.picked(), b);
            assert!(
                start.elapsed() < Duration::from_secs(4),
                "{:?}",
                start.elapsed()
            );

            // The same when the place comes free because pod a answered a
            // request that was sent to pod b.
            let anywhere = waiter(None);
            giong::time::sleep(Duration::from_millis(20)).await;
            let start = std::time::Instant::now();
            on_b.served_by(&a);
            let again_b = anywhere.await.unwrap().unwrap();
            assert_eq!(again_b.picked(), b);
            assert!(
                start.elapsed() < Duration::from_secs(4),
                "{:?}",
                start.elapsed()
            );

            // And the first gets pod a once both its requests are done.
            drop(on_a);
            drop(on_b);
            assert_eq!(only_a.await.unwrap().unwrap().picked(), a);
            drop(again_b);
        });
    }

    #[test]
    fn ipv6_addresses_are_bracketed() {
        assert_eq!(join("fd00::7", 8000), "[fd00::7]:8000");
        let pods = Pods::new(None, Duration::from_millis(10));
        pods.set(&[("fd00::7".to_owned(), 8000)]);
        let subset = vec!["fd00::7".to_owned()];
        let held = pods.try_pick(None, Some(&subset)).unwrap();
        assert_eq!(held.picked(), "[fd00::7]:8000");
    }
}
