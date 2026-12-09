//! [`RateLimit`]: at most so many requests per client in a time window.

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::fmt;
use std::hash::{BuildHasher, BuildHasherDefault, Hasher};
use std::net::{IpAddr, SocketAddr};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use giong::error::Code;

use crate::json::JsonWriter;
use crate::log::Sink;
use crate::{Error, Middleware, Next, Req, Response};

/// Default for [`RateLimit::max_keys`].
const DEFAULT_MAX_KEYS: usize = 100_000;
/// Longest policy name, in bytes.
const MAX_NAME: usize = 64;
/// How often, at most, a full table writes its `GIONG-E1218` line.
const FULL_LOG_EVERY: Duration = Duration::from_secs(60);
const NANOS: u64 = 1_000_000_000;

/// Answers `429 Too Many Requests` (`GIONG-E1216`) to a client that sends
/// more than `requests` requests per `per`, and tells every client where it
/// stands in the `RateLimit-Policy` and `RateLimit` header fields of the
/// IETF draft (draft-ietf-httpapi-ratelimit-headers-12).
///
/// ```no_run
/// use std::time::Duration;
/// use giong_web::middleware::RateLimit;
/// use giong_web::Router;
///
/// # async fn handler(_: giong_web::Req) -> Result<giong_web::Response, giong_web::Error> { todo!() }
/// let api = Router::new()
///     .get("/search", handler)
///     // 100 requests a minute per client address, in bursts of up to 20.
///     .layer(RateLimit::per_ip("search", 100, Duration::from_secs(60)).burst(20))
///     // 10,000 an hour per API key; requests without one are not counted.
///     .layer(RateLimit::per_key("api-key", 10_000, Duration::from_secs(3600), |req| {
///         req.header_str("x-api-key").map(str::to_owned)
///     }))
///     .build(());
/// ```
///
/// # How it counts
///
/// The limit is a generic cell rate algorithm (GCRA): a request is let
/// through when the client's bucket has room, and the bucket empties at
/// `requests` per `per`, evenly. A client that sent nothing for a while may
/// send [`burst`](Self::burst) requests at once (default: `requests`), then
/// one every `per / requests`. Each key costs one 64-bit time and its
/// 64-bit hash (16 bytes, plus the hash table's spare room); no timer runs.
///
/// One table counts each name for the whole process: every worker, every
/// router and every route that uses a `RateLimit` of that name shares it,
/// so a client gets the same limit whatever worker its connection lands on.
/// Two of the same name must have the same settings. The table goes away
/// with the last `RateLimit` of its name.
///
/// # Keys
///
/// [`per_ip`](Self::per_ip) counts by the client's address as the
/// connection shows it: an IPv6 address by its /64 network, since one
/// client is usually given a whole /64; an IPv4 address mapped into IPv6 as
/// that IPv4 address. Behind a proxy or load balancer every request comes
/// from the proxy's address: use [`per_key`](Self::per_key) with the header
/// the proxy sets (and that only it can set). Requests without a key (over
/// a Unix socket, or where `per_key`'s function answers `None`) pass
/// without being counted, and their responses carry no `RateLimit` field.
///
/// # Headers
///
/// Every response to a counted request carries `RateLimit:
/// "<name>";a=<requests left>;w=<seconds until the bucket is empty>`. A
/// `429` also carries `Retry-After` (seconds until the next request would
/// pass) and `RateLimit-Policy: "<name>";q=<requests>;w=<per, in seconds>`.
///
/// # A full table
///
/// [`max_keys`](Self::max_keys) bounds the table's memory. When a new key
/// finds it full, keys whose bucket has emptied are dropped (they count as
/// a fresh client anyway). If none has, the new key is let through
/// uncounted: a flood of addresses could otherwise lock out the clients
/// already there. Such requests are logged on standard error, as a JSON
/// line with `GIONG-E1218` at most once a minute per table, with how many
/// passed uncounted.
pub struct RateLimit<S = ()> {
    key: KeyOf<S>,
    table: Arc<Table>,
    /// `"<name>";q=<requests>;w=<seconds>`.
    policy: Rc<str>,
}

impl<S> Clone for RateLimit<S> {
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            table: self.table.clone(),
            policy: self.policy.clone(),
        }
    }
}

impl<S> fmt::Debug for RateLimit<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = &self.table.settings;
        f.debug_struct("RateLimit")
            .field("name", &s.name)
            .field(
                "by",
                &if matches!(self.key, KeyOf::Ip) {
                    "ip"
                } else {
                    "key"
                },
            )
            .field("requests", &s.requests)
            .field("per", &Duration::from_secs(s.per_secs))
            .field("burst", &s.burst)
            .field("max_keys", &s.max_keys)
            .finish()
    }
}

/// `per_key`'s function.
type KeyFn<S> = dyn Fn(&Req<S>) -> Option<String>;

/// What a request is counted by.
enum KeyOf<S> {
    Ip,
    Key(Rc<KeyFn<S>>),
}

impl<S> Clone for KeyOf<S> {
    fn clone(&self) -> Self {
        match self {
            Self::Ip => Self::Ip,
            Self::Key(f) => Self::Key(f.clone()),
        }
    }
}

impl<S> RateLimit<S> {
    /// `requests` requests per `per`, counted by the client's address (an
    /// IPv6 address by its /64 network).
    ///
    /// # Panics
    ///
    /// Panics (`GIONG-E1213`) if `name` is empty, longer than 64 bytes or
    /// has characters other than `A-Z a-z 0-9 - _ .`; if `requests` is
    /// zero or more than a million a second; if `per` is not a whole
    /// number of seconds, at least one; or if a live `RateLimit` of the
    /// same name has other settings.
    #[track_caller]
    pub fn per_ip(name: &str, requests: u32, per: Duration) -> Self {
        Self::build(name, requests, per, KeyOf::Ip)
    }

    /// `requests` requests per `per`, counted by the key `key` gives for
    /// each request: an API key from a header, the user a login set. A
    /// request it gives `None` for passes uncounted.
    ///
    /// Keys are kept as 64-bit hashes under a key drawn at random when the
    /// table is made, so two keys share a count by chance with odds of
    /// about one in 2^64 per pair, and nobody can choose keys that do.
    ///
    /// # Panics
    ///
    /// As [`per_ip`](Self::per_ip).
    #[track_caller]
    pub fn per_key(
        name: &str,
        requests: u32,
        per: Duration,
        key: impl Fn(&Req<S>) -> Option<String> + 'static,
    ) -> Self {
        Self::build(name, requests, per, KeyOf::Key(Rc::new(key)))
    }

    /// How many requests a client that sent nothing for a while may send
    /// at once (default: `requests`). With `burst(1)`, requests are spread
    /// evenly: one every `per / requests`.
    ///
    /// # Panics
    ///
    /// Panics (`GIONG-E1213`) if `n` is zero, or if a live `RateLimit` of
    /// the same name has other settings.
    #[track_caller]
    pub fn burst(self, n: u32) -> Self {
        if n == 0 {
            super::invalid_config(
                format!(
                    "RateLimit::burst: a burst of 0 for {:?} lets no request through",
                    self.name()
                ),
                "give a burst of at least 1, or leave it out to allow `requests` at once.",
            );
        }
        let mut settings = self.table.settings.clone();
        settings.burst = n;
        self.with(settings)
    }

    /// The most keys the table holds (default: 100,000, about 2.5 MB). See
    /// the type's documentation for what happens when it is full.
    ///
    /// # Panics
    ///
    /// Panics (`GIONG-E1213`) if `n` is zero, or if a live `RateLimit` of
    /// the same name has other settings.
    #[track_caller]
    pub fn max_keys(self, n: usize) -> Self {
        if n == 0 {
            super::invalid_config(
                format!(
                    "RateLimit::max_keys: a table of 0 keys for {:?} counts nothing",
                    self.name()
                ),
                "give at least 1, or leave it out for 100,000.",
            );
        }
        let mut settings = self.table.settings.clone();
        settings.max_keys = n;
        self.with(settings)
    }

    fn name(&self) -> &str {
        &self.table.settings.name
    }

    #[track_caller]
    fn build(name: &str, requests: u32, per: Duration, key: KeyOf<S>) -> Self {
        let valid = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.');
        if name.is_empty() || name.len() > MAX_NAME || !name.bytes().all(valid) {
            super::invalid_config(
                format!("RateLimit: {name:?} is not a policy name"),
                "use 1 to 64 characters from A-Z a-z 0-9 - _ . such as \"api\".",
            );
        }
        if per.subsec_nanos() != 0 || per.as_secs() == 0 {
            super::invalid_config(
                format!("RateLimit {name:?}: a window of {per:?} is not a whole number of seconds"),
                "give a window of whole seconds, at least one, such as Duration::from_secs(60): \
                 the RateLimit header fields count in seconds.",
            );
        }
        if requests == 0 {
            super::invalid_config(
                format!("RateLimit {name:?}: 0 requests per window lets no request through"),
                "give at least 1 request per window.",
            );
        }
        if u64::from(requests) > per.as_secs().saturating_mul(1_000_000) {
            super::invalid_config(
                format!("RateLimit {name:?}: {requests} requests per {per:?} is more than a million a second"),
                "a limit that high counts nothing a client can send; leave it out.",
            );
        }
        let settings = Settings {
            name: name.into(),
            by_ip: matches!(key, KeyOf::Ip),
            requests,
            per_secs: per.as_secs(),
            burst: requests,
            max_keys: DEFAULT_MAX_KEYS,
        };
        let policy = format!("\"{name}\";q={requests};w={}", per.as_secs()).into();
        Self {
            key,
            table: Table::shared(None, settings),
            policy,
        }
    }

    #[track_caller]
    fn with(self, settings: Settings) -> Self {
        let table = Table::shared(Some(&self.table), settings);
        Self { table, ..self }
    }
}

impl<S: 'static> Middleware<S> for RateLimit<S> {
    async fn call(&self, req: Req<S>, next: Next<'_, S>) -> Result<Response, Error> {
        let hash = match &self.key {
            KeyOf::Ip => req.peer_addr().map(|a| self.table.hash_ip(a)),
            KeyOf::Key(f) => f(&req).map(|k| self.table.hash_key(k.as_bytes())),
        };
        let Some(hash) = hash else {
            return Ok(next.run(req).await);
        };
        let name = &self.table.settings.name;
        match self.table.check(hash, self.table.now()) {
            Verdict::Pass { left, empty_in } | Verdict::Uncounted { left, empty_in } => {
                let resp = next.run(req).await;
                let mut field = Field::new();
                field.push(b"\"");
                field.push(name.as_bytes());
                field.push(b"\";a=");
                field.number(left);
                field.push(b";w=");
                field.number(ceil_secs(empty_in));
                Ok(resp.header("RateLimit", field.as_str()))
            }
            Verdict::Refuse { retry_in } => {
                let secs = ceil_secs(retry_in);
                let s = &self.table.settings;
                Err(Error::coded(
                    429,
                    Code::WebRateLimited,
                    format!(
                        "over the rate limit {name:?} of {} requests per {} s; retry in {secs} s",
                        s.requests, s.per_secs
                    ),
                )
                .with_header("Retry-After", secs.to_string())
                .with_header("RateLimit-Policy", self.policy.to_string())
                .with_header("RateLimit", format!("\"{name}\";a=0;w={secs}")))
            }
        }
    }
}

/// A `RateLimit` field value, built on the stack: a name of at most 64
/// bytes and two numbers of at most 20 digits fit.
struct Field {
    buf: [u8; 128],
    len: usize,
}

impl Field {
    fn new() -> Self {
        Self {
            buf: [0; 128],
            len: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
    }

    fn number(&mut self, mut n: u64) {
        let mut digits = [0u8; 20];
        let mut at = digits.len();
        loop {
            at -= 1;
            digits[at] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        self.push(&digits[at..]);
    }

    fn as_str(&self) -> &str {
        // Only ASCII is pushed: a checked name, quotes, digits.
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

/// Whole seconds, rounded up, at least one: `w` and `Retry-After` are
/// whole seconds, and `w` must not be zero.
fn ceil_secs(nanos: u64) -> u64 {
    nanos.div_ceil(NANOS).max(1)
}

/// A table's settings: two `RateLimit`s share a table only when these are
/// equal.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Settings {
    name: Box<str>,
    by_ip: bool,
    requests: u32,
    per_secs: u64,
    burst: u32,
    max_keys: usize,
}

/// What [`Table::check`] decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// Counted and let through: `left` more may come now, and the bucket
    /// is empty again in `empty_in` nanoseconds.
    Pass { left: u64, empty_in: u64 },
    /// Let through uncounted, the table being full: the fields describe a
    /// fresh client.
    Uncounted { left: u64, empty_in: u64 },
    /// Over the limit: the next request passes in `retry_in` nanoseconds.
    Refuse { retry_in: u64 },
}

/// The process's tables, by name.
fn tables() -> MutexGuard<'static, HashMap<Box<str>, Weak<Table>>> {
    static TABLES: OnceLock<Mutex<HashMap<Box<str>, Weak<Table>>>> = OnceLock::new();
    TABLES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// One name's counts: a time per key, in shards so that workers seldom
/// wait for each other.
struct Table {
    settings: Settings,
    /// Nanoseconds between two requests at the steady rate.
    interval: u64,
    /// How far ahead of now a bucket may run: `burst` intervals.
    allowance: u64,
    /// Keys per shard.
    shard_cap: usize,
    shards: Box<[Shard]>,
    hasher: RandomState,
    epoch: Instant,
    /// Requests let through uncounted since the last `GIONG-E1218` line.
    uncounted: AtomicU64,
    /// When the last such line was written, in nanoseconds since `epoch`
    /// (`u64::MAX`: never).
    logged_at: AtomicU64,
}

#[repr(align(128))]
struct Shard(Mutex<Bucket>);

#[derive(Default)]
struct Bucket {
    /// Key hash to its theoretical arrival time (TAT), in nanoseconds since
    /// the table's epoch.
    times: HashMap<u64, u64, BuildHasherDefault<Unhashed>>,
    /// While full: nothing to drop before this time, the earliest TAT.
    full_until: u64,
}

impl Table {
    /// The live table named `settings.name`, made if there is none. `own`
    /// is the table the caller held until now, which it is about to drop
    /// (a builder method changing a setting): when it is the only holder,
    /// it does not count as a live table with other settings.
    #[track_caller]
    fn shared(own: Option<&Arc<Table>>, settings: Settings) -> Arc<Table> {
        let mut tables = tables();
        tables.retain(|_, t| t.strong_count() > 0);
        if let Some(live) = tables.get(&settings.name).and_then(Weak::upgrade) {
            if live.settings == settings {
                return live;
            }
            let only_ours =
                own.is_some_and(|o| Arc::ptr_eq(o, &live)) && Arc::strong_count(&live) == 2;
            if !only_ours {
                drop(tables);
                super::invalid_config(
                    format!(
                        "RateLimit {:?}: another RateLimit of that name has other settings \
                         ({:?} here, {:?} there)",
                        settings.name, settings, live.settings
                    ),
                    "give every RateLimit of one name the same settings, or give them different names.",
                );
            }
        }
        let table = Arc::new(Table::new(settings));
        tables.insert(table.settings.name.clone(), Arc::downgrade(&table));
        table
    }

    fn new(settings: Settings) -> Table {
        let per = settings.per_secs.saturating_mul(NANOS);
        let interval = (per / u64::from(settings.requests)).max(1);
        let allowance = interval.saturating_mul(u64::from(settings.burst));
        // One shard per 1,024 keys, up to 64: a small table stays exact
        // about its size, a large one spreads its workers' locks.
        let shards = (settings.max_keys / 1024)
            .clamp(1, 64)
            .next_power_of_two()
            .min(64);
        let shard_cap = settings.max_keys.div_ceil(shards);
        Table {
            settings,
            interval,
            allowance,
            shard_cap,
            shards: (0..shards).map(|_| Shard(Mutex::default())).collect(),
            hasher: RandomState::new(),
            epoch: Instant::now(),
            uncounted: AtomicU64::new(0),
            logged_at: AtomicU64::new(u64::MAX),
        }
    }

    fn now(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    /// An address's key: IPv4 as itself, IPv6 by its /64.
    fn hash_ip(&self, addr: SocketAddr) -> u64 {
        let mut h = self.hasher.build_hasher();
        match addr.ip() {
            IpAddr::V4(v4) => h.write_u32(u32::from(v4)),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => h.write_u32(u32::from(v4)),
                None => h.write_u64((u128::from(v6) >> 64) as u64),
            },
        }
        h.finish()
    }

    fn hash_key(&self, key: &[u8]) -> u64 {
        let mut h = self.hasher.build_hasher();
        h.write(key);
        h.finish()
    }

    /// Counts a request of the key hashed to `hash` at `now`.
    fn check(&self, hash: u64, now: u64) -> Verdict {
        // The hash table indexes by the low bits and tags by the top seven:
        // the shard takes bits in between.
        let shard = ((hash >> 32) as usize) & (self.shards.len() - 1);
        let mut bucket = self.shards[shard]
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(tat) = bucket.times.get_mut(&hash) {
            return self.count(tat, now);
        }
        if bucket.times.len() >= self.shard_cap
            && (now < bucket.full_until || !self.drop_empty(&mut bucket, now))
        {
            drop(bucket);
            self.count_uncounted(now);
            return self.fresh();
        }
        let mut tat = now;
        let verdict = self.count(&mut tat, now);
        // A first request always passes: `burst` is at least one.
        bucket.times.insert(hash, tat);
        verdict
    }

    /// Counts a request at `now` against the bucket whose TAT is `tat`.
    fn count(&self, tat: &mut u64, now: u64) -> Verdict {
        let next = (*tat).max(now).saturating_add(self.interval);
        let ahead = next - now;
        if ahead > self.allowance {
            return Verdict::Refuse {
                retry_in: ahead - self.allowance,
            };
        }
        *tat = next;
        Verdict::Pass {
            left: (self.allowance - ahead) / self.interval,
            empty_in: ahead,
        }
    }

    /// What a fresh client's first request sees.
    fn fresh(&self) -> Verdict {
        Verdict::Uncounted {
            left: u64::from(self.settings.burst) - 1,
            empty_in: self.interval,
        }
    }

    /// Drops the keys whose bucket is empty at `now`. `false` when none
    /// was, after noting the earliest time one will be.
    fn drop_empty(&self, bucket: &mut Bucket, now: u64) -> bool {
        let before = bucket.times.len();
        bucket.times.retain(|_, tat| *tat > now);
        if bucket.times.len() < before {
            return true;
        }
        bucket.full_until = bucket.times.values().copied().min().unwrap_or(now);
        false
    }

    /// Counts a request let through uncounted, and writes a `GIONG-E1218`
    /// line when the last one is more than a minute old.
    fn count_uncounted(&self, now: u64) {
        self.uncounted.fetch_add(1, Ordering::Relaxed);
        let last = self.logged_at.load(Ordering::Relaxed);
        let every = FULL_LOG_EVERY.as_nanos() as u64;
        if last != u64::MAX && now.saturating_sub(last) < every {
            return;
        }
        if self
            .logged_at
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let passed = self.uncounted.swap(0, Ordering::Relaxed);
        let err = giong::error::Error::new(
            Code::WebRateLimitTableFull,
            format!(
                "the rate limit table {:?} is full ({} keys): {passed} request(s) passed uncounted",
                self.settings.name, self.settings.max_keys
            ),
            "raise RateLimit::max_keys if this many clients are real; otherwise a flood of \
             addresses or keys is passing the limit.",
        );
        let mut line = JsonWriter::with_capacity(320);
        line.str("ts", &crate::log::timestamp(SystemTime::now()));
        line.str("level", "warn");
        line.str("event", "rate_limit_table_full");
        line.str("name", &self.settings.name);
        line.u64("uncounted", passed);
        line.str("code", &err.code().to_string());
        line.str("error", &err.to_string());
        Sink::Stderr.write(&line.finish_line());
    }
}

/// A hasher that keeps a key that is already a SipHash output as it is.
#[derive(Default)]
struct Unhashed(u64);

impl Hasher for Unhashed {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 << 8) | u64::from(b);
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(name: &str, requests: u32, per_secs: u64, burst: u32, max_keys: usize) -> Settings {
        Settings {
            name: name.into(),
            by_ip: false,
            requests,
            per_secs,
            burst,
            max_keys,
        }
    }

    const S: u64 = NANOS;

    #[test]
    fn a_burst_passes_then_one_per_interval() {
        // 3 per 3 s: one a second, bursts of 3.
        let t = Table::new(settings("t", 3, 3, 3, 10));
        assert_eq!(
            t.check(1, 0),
            Verdict::Pass {
                left: 2,
                empty_in: S
            }
        );
        assert_eq!(
            t.check(1, 0),
            Verdict::Pass {
                left: 1,
                empty_in: 2 * S
            }
        );
        assert_eq!(
            t.check(1, 0),
            Verdict::Pass {
                left: 0,
                empty_in: 3 * S
            }
        );
        assert_eq!(t.check(1, 0), Verdict::Refuse { retry_in: S });
        assert_eq!(t.check(1, S / 2), Verdict::Refuse { retry_in: S / 2 });
        // Another key has its own bucket.
        assert_eq!(
            t.check(2, S / 2),
            Verdict::Pass {
                left: 2,
                empty_in: S
            }
        );
        assert_eq!(
            t.check(1, S),
            Verdict::Pass {
                left: 0,
                empty_in: 3 * S
            }
        );
        // Empty again after the whole window.
        assert_eq!(
            t.check(1, 10 * S),
            Verdict::Pass {
                left: 2,
                empty_in: S
            }
        );
    }

    #[test]
    fn burst_one_spreads_requests_evenly() {
        let t = Table::new(settings("t", 10, 1, 1, 10));
        let i = S / 10;
        assert!(matches!(t.check(7, 0), Verdict::Pass { left: 0, .. }));
        assert_eq!(t.check(7, i - 1), Verdict::Refuse { retry_in: 1 });
        assert!(matches!(t.check(7, i), Verdict::Pass { .. }));
    }

    /// Against a reference written the other way round: a request passes
    /// when fewer than `burst` requests have been counted in the
    /// `allowance` before its slot, slots spaced `interval` apart.
    #[test]
    fn agrees_with_a_reference_model() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..200 {
            let requests = (rand() % 20 + 1) as u32;
            let burst = (rand() % 25 + 1) as u32;
            let per_secs = rand() % 5 + 1;
            let t = Table::new(settings("m", requests, per_secs, burst, 10));
            let (interval, allowance) = (t.interval, t.allowance);
            // The reference: a virtual queue that drains one per interval.
            let mut tat = 0u64;
            let mut now = 0u64;
            for _ in 0..300 {
                now += rand() % (2 * interval);
                let got = t.check(42, now);
                let next = tat.max(now) + interval;
                if next - now <= allowance {
                    tat = next;
                    let left = (allowance - (next - now)) / interval;
                    assert_eq!(
                        got,
                        Verdict::Pass {
                            left,
                            empty_in: next - now
                        },
                        "round {round}"
                    );
                } else {
                    assert_eq!(
                        got,
                        Verdict::Refuse {
                            retry_in: next - now - allowance
                        },
                        "round {round}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_full_table_drops_empty_buckets_then_fails_open() {
        let t = Table::new(settings("full-table-unit", 1, 10, 1, 2));
        assert_eq!(t.shards.len(), 1);
        assert!(matches!(t.check(1, 0), Verdict::Pass { .. }));
        assert!(matches!(t.check(2, S), Verdict::Pass { .. }));
        // Full, and no bucket is empty: a third key passes uncounted, and
        // the table remembers when the first one empties (10 s).
        assert!(matches!(
            t.check(3, 2 * S),
            Verdict::Uncounted { left: 0, .. }
        ));
        assert!(matches!(t.check(3, 2 * S), Verdict::Uncounted { .. }));
        assert_eq!(t.shards[0].0.lock().unwrap().full_until, 10 * S);
        assert_eq!(
            t.uncounted.load(Ordering::Relaxed),
            1,
            "one line written, one counted since"
        );
        // Known keys are still counted.
        assert!(matches!(t.check(1, 3 * S), Verdict::Refuse { .. }));
        // Key 1's bucket empties at 10 s: key 3 takes its place.
        assert!(matches!(t.check(3, 10 * S), Verdict::Pass { .. }));
        assert!(matches!(t.check(3, 10 * S), Verdict::Refuse { .. }));
        assert_eq!(t.shards[0].0.lock().unwrap().times.len(), 2);
    }

    #[test]
    fn addresses_group_ipv6_by_64_and_unmap_ipv4() {
        let t = Table::new(settings("ip", 1, 1, 1, 10));
        let h = |s: &str| t.hash_ip(s.parse().unwrap());
        assert_eq!(h("[2001:db8:1:2::1]:1"), h("[2001:db8:1:2:ffff::9]:2"));
        assert_ne!(h("[2001:db8:1:2::1]:1"), h("[2001:db8:1:3::1]:1"));
        assert_eq!(h("192.0.2.7:80"), h("[::ffff:192.0.2.7]:81"));
        assert_ne!(h("192.0.2.7:80"), h("192.0.2.8:80"));
    }

    #[test]
    fn large_tables_have_shards() {
        let t = Table::new(settings("big", 1, 1, 1, DEFAULT_MAX_KEYS));
        assert_eq!(t.shards.len(), 64);
        assert_eq!(t.shard_cap, DEFAULT_MAX_KEYS.div_ceil(64));
        let t = Table::new(settings("small", 1, 1, 1, 5000));
        assert_eq!(t.shards.len(), 4);
    }

    #[test]
    fn one_name_one_table() {
        let a = RateLimit::<()>::per_ip("unit-shared", 5, Duration::from_secs(1));
        let b = RateLimit::<()>::per_ip("unit-shared", 5, Duration::from_secs(1));
        assert!(Arc::ptr_eq(&a.table, &b.table));
        // A builder method on the only holder replaces its table.
        let c = RateLimit::<()>::per_ip("unit-alone", 5, Duration::from_secs(1)).burst(2);
        assert_eq!(c.table.settings.burst, 2);
        // Gone with the last holder: the name is free for other settings.
        drop((a, b));
        let d = RateLimit::<()>::per_ip("unit-shared", 6, Duration::from_secs(1));
        assert_eq!(d.table.settings.requests, 6);
    }

    #[track_caller]
    fn panics_with_e1213(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
        let err = std::panic::catch_unwind(f).expect_err("should panic");
        let msg = err.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(msg.contains("GIONG-E1213"), "{msg}");
        msg
    }

    #[test]
    fn settings_that_cannot_work_panic() {
        let sec = Duration::from_secs(1);
        panics_with_e1213(|| drop(RateLimit::<()>::per_ip("", 1, sec)));
        panics_with_e1213(|| drop(RateLimit::<()>::per_ip("a b", 1, sec)));
        panics_with_e1213(|| drop(RateLimit::<()>::per_ip("q\"", 1, sec)));
        panics_with_e1213(|| drop(RateLimit::<()>::per_ip(&"x".repeat(65), 1, sec)));
        panics_with_e1213(|| drop(RateLimit::<()>::per_ip("p", 0, sec)));
        panics_with_e1213(|| drop(RateLimit::<()>::per_ip("p", 1, Duration::from_millis(1500))));
        panics_with_e1213(|| drop(RateLimit::<()>::per_ip("p", 1, Duration::ZERO)));
        panics_with_e1213(|| drop(RateLimit::<()>::per_ip("p", 1_000_001, sec)));
        panics_with_e1213(|| drop(RateLimit::<()>::per_ip("p", 1, sec).burst(0)));
        panics_with_e1213(|| drop(RateLimit::<()>::per_ip("p", 1, sec).max_keys(0)));
        let _keep = RateLimit::<()>::per_ip("unit-conflict", 5, sec);
        let msg = panics_with_e1213(|| drop(RateLimit::<()>::per_ip("unit-conflict", 6, sec)));
        assert!(msg.contains("other settings"), "{msg}");
        panics_with_e1213(|| drop(RateLimit::<()>::per_ip("unit-conflict", 5, sec).burst(1)));
        panics_with_e1213(|| drop(RateLimit::<()>::per_key("unit-conflict", 5, sec, |_| None)));
    }
}
