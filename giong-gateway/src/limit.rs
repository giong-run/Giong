//! Rate limits per model and API key ([`Model::rate_limit`]), and the
//! `usage` an engine reports, which sets a request's token charge right.
//!
//! [`Model::rate_limit`]: crate::Model::rate_limit

use std::sync::{Arc, Mutex};
use std::time::Instant;

use giong_json::Value;

use crate::error::{Error, ErrorKind};

/// The buckets of one model: a pair for each of its [`places`].
#[derive(Debug)]
pub(crate) struct Limiter {
    requests_per_min: u32,
    tokens_per_min: u32,
    buckets: Vec<Mutex<Buckets>>,
    /// Whether the clients are told that the limit is each key's own.
    per_key: bool,
}

/// How many places the rate limits and the fair queues of a gateway with
/// `keys` API keys have: one for each key (one in all without keys), and
/// one for its own jobs, so that bulk work never uses up a client's share.
pub(crate) fn places(keys: usize) -> usize {
    jobs_place(keys) + usize::from(cfg!(feature = "jobs"))
}

/// The place of the gateway's own jobs, after those of the clients.
pub(crate) fn jobs_place(keys: usize) -> usize {
    keys.max(1)
}

#[derive(Debug)]
struct Buckets {
    /// What each holds, which may be below 0 for tokens (a debt, from
    /// answers longer than their estimate).
    requests: f64,
    tokens: f64,
    at: Instant,
}

/// What a request was charged, to be set right when its answer ends.
#[derive(Debug)]
pub(crate) struct Charge {
    limiter: Arc<Limiter>,
    key: usize,
    estimate: u64,
}

impl Limiter {
    /// The limiter of a model with these limits, `None` when both are 0.
    pub(crate) fn new(requests_per_min: u32, tokens_per_min: u32, keys: usize) -> Option<Limiter> {
        if requests_per_min == 0 && tokens_per_min == 0 {
            return None;
        }
        let now = Instant::now();
        Some(Limiter {
            requests_per_min,
            tokens_per_min,
            per_key: keys > 1,
            buckets: (0..places(keys))
                .map(|_| {
                    Mutex::new(Buckets {
                        requests: f64::from(requests_per_min),
                        tokens: f64::from(tokens_per_min),
                        at: now,
                    })
                })
                .collect(),
        })
    }

    /// Lets in a request of key `key` whose prompt is about `estimate`
    /// tokens, and charges it a request and those tokens.
    ///
    /// # Errors
    ///
    /// `GIONG-E4405` when the key has used its requests of the minute,
    /// `GIONG-E4406` when its tokens; each says how long to wait.
    pub(crate) fn admit(
        self: &Arc<Self>,
        key: usize,
        estimate: u64,
        model: &str,
    ) -> Result<Charge, Error> {
        self.admit_at(key, estimate, model, Instant::now())
    }

    fn admit_at(
        self: &Arc<Self>,
        key: usize,
        estimate: u64,
        model: &str,
        now: Instant,
    ) -> Result<Charge, Error> {
        let mut b = self.buckets[key].lock().unwrap_or_else(|e| e.into_inner());
        let elapsed = now.saturating_duration_since(b.at).as_secs_f64();
        b.at = now;
        let rpm = f64::from(self.requests_per_min);
        let tpm = f64::from(self.tokens_per_min);
        b.requests = (b.requests + elapsed * rpm / 60.0).min(rpm);
        b.tokens = (b.tokens + elapsed * tpm / 60.0).min(tpm);
        if self.requests_per_min > 0 && b.requests < 1.0 {
            let wait = (1.0 - b.requests) * 60.0 / rpm;
            return Err(Error::new(
                ErrorKind::RateLimited,
                format!(
                    "model \"{model}\" takes {} requests a minute{}; the next is let in {}",
                    self.requests_per_min,
                    per_key(self.per_key),
                    in_secs(wait)
                ),
            )
            .retry_after(wait));
        }
        // A prompt over a minute's worth waits for a full bucket, not forever.
        let need = (estimate as f64).min(tpm);
        if self.tokens_per_min > 0 && b.tokens < need {
            let wait = (need - b.tokens) * 60.0 / tpm;
            return Err(Error::new(
                ErrorKind::TokenRateLimited,
                format!(
                    "model \"{model}\" takes {} tokens a minute{}; this request's prompt is \
                     about {estimate} tokens and is let in {}",
                    self.tokens_per_min,
                    per_key(self.per_key),
                    in_secs(wait)
                ),
            )
            .retry_after(wait));
        }
        if self.requests_per_min > 0 {
            b.requests -= 1.0;
        }
        if self.tokens_per_min > 0 {
            b.tokens -= estimate as f64;
        }
        Ok(Charge {
            limiter: self.clone(),
            key,
            estimate,
        })
    }

    #[cfg(test)]
    fn tokens(&self, key: usize) -> f64 {
        self.buckets[key].lock().unwrap().tokens
    }
}

fn per_key(is: bool) -> &'static str {
    if is {
        " per API key"
    } else {
        ""
    }
}

fn in_secs(wait: f64) -> String {
    format!("in {:.1} s", wait.max(0.1))
}

impl Charge {
    /// Sets the token charge right from the answer's `usage`: the tokens
    /// the engine worked on take the estimate's place. Without a usage,
    /// the estimate stands.
    pub(crate) fn settle(self, used: Option<u64>) {
        let Some(used) = used else { return };
        if self.limiter.tokens_per_min == 0 {
            return;
        }
        let mut b = self.limiter.buckets[self.key]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tpm = f64::from(self.limiter.tokens_per_min);
        // A debt is kept, up to a minute's worth.
        b.tokens = (b.tokens + self.estimate as f64 - used as f64).clamp(-tpm, tpm);
    }
}

/// The tokens a prompt of `body_len` bytes is taken to have before the
/// engine says: a token per 4 bytes, about what tokenizers give for
/// English and code in JSON.
pub(crate) fn estimate(body_len: usize) -> u64 {
    (body_len as u64).div_ceil(4)
}

/// The tokens an answer's `usage` says the engine worked on: the prompt's
/// it computed (less those read from its prompt cache), those it read from
/// the cache, and the answer's. Counts only grow along a stream, so the
/// largest of each is kept.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Usage {
    computed: u64,
    cached: u64,
    output: u64,
    seen: bool,
}

impl Usage {
    /// Takes in a `usage` object of either API: OpenAI's `prompt_tokens`
    /// counts cache reads (`prompt_tokens_details.cached_tokens`) too, and
    /// so does the `input_tokens` of its Responses API, told by its
    /// `input_tokens_details`; Anthropic's `input_tokens` does not
    /// (`cache_read_input_tokens`), and `cache_creation_input_tokens` were
    /// computed.
    pub(crate) fn note(&mut self, u: &Value) {
        let n = |v: Option<&Value>| v.and_then(Value::as_u64);
        let mut any = false;
        if let Some(p) = n(u.get("prompt_tokens")) {
            let cached = n(u.pointer("/prompt_tokens_details/cached_tokens")).unwrap_or(0);
            self.computed = self.computed.max(p.saturating_sub(cached));
            self.cached = self.cached.max(cached);
            any = true;
        }
        if let (Some(i), Some(details)) = (n(u.get("input_tokens")), u.get("input_tokens_details"))
        {
            let cached = n(details.get("cached_tokens")).unwrap_or(0);
            self.computed = self.computed.max(i.saturating_sub(cached));
            self.cached = self.cached.max(cached);
            any = true;
        } else if let Some(i) = n(u.get("input_tokens")) {
            let creation = n(u.get("cache_creation_input_tokens")).unwrap_or(0);
            let read = n(u.get("cache_read_input_tokens")).unwrap_or(0);
            self.computed = self.computed.max(i.saturating_add(creation));
            self.cached = self.cached.max(read);
            any = true;
        }
        for k in ["completion_tokens", "output_tokens"] {
            if let Some(o) = n(u.get(k)) {
                self.output = self.output.max(o);
                any = true;
            }
        }
        self.seen |= any;
    }

    /// Takes in every `usage` object in `json` (a whole answer, or an
    /// event's data), wherever it is: only those objects are parsed.
    pub(crate) fn note_in(&mut self, json: &[u8]) {
        let mut at = 0;
        while let Some(i) = find_usage(&json[at..]) {
            at += i + 7;
            if let Some(object) = object_after_colon(&json[at..]) {
                if let Ok(v) = giong_json::parse_bytes(object) {
                    self.note(&v);
                }
                at += object.len();
            }
        }
    }

    /// The tokens the engine worked on (computed and answered), if any
    /// usage was seen.
    pub(crate) fn worked(&self) -> Option<u64> {
        self.seen.then(|| self.computed.saturating_add(self.output))
    }

    /// Computed, cached and output tokens; 0 each without a usage.
    pub(crate) fn parts(&self) -> (u64, u64, u64) {
        (self.computed, self.cached, self.output)
    }
}

/// The JSON object that follows `: ` at the start of `s`, up to its
/// closing brace (strings and their escapes skipped), if there is one.
fn object_after_colon(s: &[u8]) -> Option<&[u8]> {
    let ws = |c: &u8| matches!(c, b' ' | b'\t' | b'\r' | b'\n');
    let colon = s.iter().position(|c| !ws(c))?;
    if s[colon] != b':' {
        return None;
    }
    let open = colon + 1 + s[colon + 1..].iter().position(|c| !ws(c))?;
    if s[open] != b'{' {
        return None;
    }
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for (i, &c) in s.iter().enumerate().skip(open) {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            b'"' => in_string = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[open..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Finds `usage` in a streamed answer as it passes: only the events that
/// carry the word are parsed. An event cut between two pieces is put
/// together first; of an event longer than [`MAX_EVENT`] only the last
/// [`TAIL`] bytes are looked into: the Responses API ends a stream with the
/// whole response, the prompt's instructions and tools in it, and its
/// usage near the end.
#[derive(Debug, Default)]
pub(crate) struct UsageScan {
    usage: Usage,
    /// The start of an event the last piece ended inside.
    carry: Vec<u8>,
    /// The current event is too long to keep whole: `carry` is its end so
    /// far.
    skipping: bool,
}

/// How much of the end of an event longer than [`MAX_EVENT`] is looked
/// into: 16 KiB. After the usage of a response come its `user`, its
/// `metadata` (16 pairs of at most 64 and 512 characters) and a few short
/// fields.
pub(crate) const TAIL: usize = 16 << 10;

/// The longest event looked into: 64 KiB.
pub(crate) const MAX_EVENT: usize = 64 << 10;

impl UsageScan {
    /// Looks at the next piece of the stream.
    pub(crate) fn feed(&mut self, piece: &[u8]) {
        if self.carry.is_empty() {
            let used = self.events(piece, 0);
            self.keep(&piece[used..]);
        } else {
            // An event (or the blank line that ends it) began in an
            // earlier piece.
            let mut buf = std::mem::take(&mut self.carry);
            // What was kept has no blank line in it, but for one that the
            // piece completes: it is not searched again.
            let from = buf.len().saturating_sub(3);
            buf.extend_from_slice(piece);
            let used = self.events(&buf, from);
            buf.drain(..used);
            self.carry = buf;
            self.trim();
        }
    }

    /// Looks into each whole event at the start of `s`, the first of
    /// which does not end in its first `from` bytes; how many bytes they
    /// take.
    fn events(&mut self, s: &[u8], mut from: usize) -> usize {
        let mut used = 0;
        while let Some(end) = event_end(&s[used + from..]).map(|end| from + end) {
            from = 0;
            let event = &s[used..used + end];
            if self.skipping || end > MAX_EVENT {
                // `event` is the end of a long one, or all of it.
                self.skipping = false;
                self.event(&event[end.saturating_sub(TAIL)..]);
            } else {
                self.event(event);
            }
            used += end;
        }
        used
    }

    fn keep(&mut self, rest: &[u8]) {
        self.carry.extend_from_slice(rest);
        self.trim();
    }

    /// Of an event too long to keep whole, only its last [`TAIL`] bytes
    /// are kept.
    fn trim(&mut self) {
        if self.carry.len() > MAX_EVENT {
            self.skipping = true;
        }
        if self.skipping && self.carry.len() > TAIL {
            let from = self.carry.len() - TAIL;
            self.carry.drain(..from);
        }
    }

    fn event(&mut self, event: &[u8]) {
        self.usage.note_in(event);
    }

    /// The bytes kept between pieces.
    #[cfg(any(test, fuzzing))]
    pub(crate) fn kept(&self) -> usize {
        self.carry.len()
    }

    /// What the stream's usage said, so far.
    pub(crate) fn usage(&self) -> Usage {
        self.usage
    }
}

/// Where the first event in `s` ends, after its blank line (`\n\n` or
/// `\r\n\r\n`).
fn event_end(s: &[u8]) -> Option<usize> {
    let mut i = 0;
    while let Some(at) = s[i..].iter().position(|&c| c == b'\n') {
        let nl = i + at;
        match s.get(nl + 1) {
            Some(b'\n') => return Some(nl + 2),
            Some(b'\r') if s.get(nl + 2) == Some(&b'\n') => return Some(nl + 3),
            _ => i = nl + 1,
        }
    }
    None
}

/// Where `"usage"` starts in `hay`. It looks for the `g`, rarer in JSON
/// than the quotes, then at the bytes around it.
fn find_usage(hay: &[u8]) -> Option<usize> {
    const NEEDLE: &[u8] = b"\"usage\"";
    let mut from = 4;
    while from < hay.len() {
        let g = from + hay[from..].iter().position(|&c| c == b'g')?;
        if hay.get(g - 4..g + 3) == Some(NEEDLE) {
            return Some(g - 4);
        }
        from = g + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use giong_json::json;
    use std::time::Duration;

    #[test]
    fn requests_refill_over_the_minute() {
        let l = Arc::new(Limiter::new(2, 0, 1).unwrap());
        let t = Instant::now();
        let a = l.admit_at(0, 10, "m", t).unwrap();
        let _b = l.admit_at(0, 10, "m", t).unwrap();
        let e = l.admit_at(0, 10, "m", t).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::RateLimited);
        assert_eq!(e.retry_after_secs(), Some(30));
        assert!(e.detail().contains("2 requests a minute"), "{}", e.detail());
        // Half a minute fills one request back.
        l.admit_at(0, 10, "m", t + Duration::from_secs(30)).unwrap();
        l.admit_at(0, 10, "m", t + Duration::from_secs(30))
            .unwrap_err();
        // Settling changes nothing without a token limit.
        a.settle(Some(1_000_000));
    }

    #[test]
    fn tokens_are_charged_then_set_right() {
        let l = Arc::new(Limiter::new(0, 1000, 1).unwrap());
        let t = Instant::now();
        let c = l.admit_at(0, 600, "m", t).unwrap();
        assert_eq!(l.tokens(0), 400.0);
        let e = l.admit_at(0, 600, "m", t).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TokenRateLimited);
        assert_eq!(e.retry_after_secs(), Some(12));
        // The engine worked on 100 tokens, not 600.
        c.settle(Some(100));
        assert_eq!(l.tokens(0), 900.0);
        // A longer answer leaves a debt.
        let c = l.admit_at(0, 100, "m", t).unwrap();
        c.settle(Some(1500));
        assert_eq!(l.tokens(0), -600.0);
        // A prompt larger than a minute's worth waits for a full bucket.
        let e = l.admit_at(0, 5000, "m", t).unwrap_err();
        assert_eq!(e.retry_after_secs(), Some(96));
        l.admit_at(0, 5000, "m", t + Duration::from_secs(96))
            .unwrap();
        // No usage keeps the estimate.
        let l = Arc::new(Limiter::new(0, 1000, 1).unwrap());
        l.admit_at(0, 300, "m", t).unwrap().settle(None);
        assert_eq!(l.tokens(0), 700.0);
    }

    #[test]
    fn each_key_has_its_own_buckets() {
        let l = Arc::new(Limiter::new(1, 0, 2).unwrap());
        let t = Instant::now();
        l.admit_at(0, 1, "m", t).unwrap();
        l.admit_at(1, 1, "m", t).unwrap();
        let e = l.admit_at(0, 1, "m", t).unwrap_err();
        assert!(e.detail().contains("per API key"), "{}", e.detail());
        assert!(Limiter::new(0, 0, 3).is_none());
    }

    #[test]
    fn reads_usage_of_both_apis() {
        let mut u = Usage::default();
        assert_eq!(u.worked(), None);
        u.note(&json!({ "prompt_tokens": 100, "completion_tokens": 20,
                        "prompt_tokens_details": { "cached_tokens": 60 } }));
        assert_eq!(u.worked(), Some(60));
        assert_eq!(u.parts(), (40, 60, 20));
        let mut u = Usage::default();
        u.note_in(
            br#"{"type":"message_start","message":{"usage":{
            "input_tokens":30,"cache_read_input_tokens":500,
            "cache_creation_input_tokens":10,"output_tokens":1}}}"#,
        );
        u.note_in(br#"{"type":"message_delta","usage" : {"output_tokens":15}}"#);
        assert_eq!(u.worked(), Some(55));
        assert_eq!(u.parts(), (40, 500, 15));
        // The word as a value, a usage in a string, an unclosed one: no usage.
        let mut u = Usage::default();
        u.note_in(br#"{"text":"usage","t2":"\"usage\": {\"output_tokens\": 9}","usage":{"output_tokens":"#);
        assert_eq!(u.worked(), None);
    }

    #[test]
    fn finds_usage_in_a_stream_cut_anywhere() {
        let stream = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7,\"output_tokens\":1}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"usage\"}}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4}}\r\n\r\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":5}}\n\n",
        )
        .as_bytes();
        for cut in 1..stream.len() {
            let mut s = UsageScan::default();
            for piece in stream.chunks(cut) {
                s.feed(piece);
            }
            // input max(7, 9), output max(1, 4, 5).
            assert_eq!(s.usage().worked(), Some(14), "pieces of {cut}");
        }
    }

    #[test]
    fn looks_into_the_end_of_an_event_too_long_to_keep() {
        // The usage is in the event's last bytes, however it is cut.
        let long = |fill: usize, usage: &str| {
            let mut event = b"data: {\"x\":\"".to_vec();
            event.resize(event.len() + fill, b'a');
            event.extend_from_slice(format!("\",\"usage\":{usage}}}\n\n").as_bytes());
            event
        };
        let event = long(MAX_EVENT, "{\"output_tokens\":3}");
        for size in [1, 7, TAIL - 1, TAIL, MAX_EVENT, event.len()] {
            let mut s = UsageScan::default();
            for piece in event.chunks(size) {
                s.feed(piece);
                assert!(s.carry.len() <= MAX_EVENT);
            }
            assert_eq!(s.usage().worked(), Some(3), "pieces of {size}");
            assert!(s.carry.is_empty() && !s.skipping);
        }
        // A usage before the event's last `TAIL` bytes is not seen.
        let mut early = b"data: {\"usage\":{\"output_tokens\":9},\"x\":\"".to_vec();
        early.resize(early.len() + MAX_EVENT, b'a');
        early.extend_from_slice(b"\"}\n\ndata: {\"usage\":{\"output_tokens\":2}}\n\n");
        let mut s = UsageScan::default();
        s.feed(&early);
        assert_eq!(s.usage().worked(), Some(2));
    }

    #[test]
    fn reads_the_usage_of_the_responses_api() {
        // Its input tokens count those read from the cache, as
        // `prompt_tokens` do.
        let mut u = Usage::default();
        u.note(
            &json!({ "input_tokens": 100, "output_tokens": 20, "total_tokens": 120,
                        "input_tokens_details": { "cached_tokens": 60, "cache_write_tokens": 30 },
                        "output_tokens_details": { "reasoning_tokens": 5 } }),
        );
        assert_eq!(u.parts(), (40, 60, 20));
        // The last event of a stream carries the whole response.
        let mut s = UsageScan::default();
        s.feed(b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"usage\":null}}\n\n");
        assert_eq!(s.usage().worked(), None);
        s.feed(b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"usage\":{\"input_tokens\":9,\"output_tokens\":4,\"input_tokens_details\":{\"cached_tokens\":0}},\"user\":null,\"metadata\":{}}}\n\n");
        assert_eq!(s.usage().parts(), (9, 0, 4));
    }
}

#[cfg(test)]
mod timing {
    use super::*;
    use std::hint::black_box;

    /// What a request costs with keys and limits on: hashing its key,
    /// letting it in and settling, and looking for `usage` in each streamed
    /// event. `cargo test --release -p giong-gateway --lib time_ -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn time_keys_and_limits() {
        let n = 1_000_000u32;
        let key = b"sk-local-0123456789abcdef0123456789abcdef";
        let t = Instant::now();
        for _ in 0..n {
            black_box(crate::sha256::digest(black_box(key)));
        }
        println!("sha256 of a 41-byte key: {:?}", t.elapsed() / n);
        let l = Arc::new(Limiter::new(u32::MAX, u32::MAX, 1).unwrap());
        let t = Instant::now();
        for _ in 0..n {
            l.admit(0, 8000, "m").unwrap().settle(Some(100));
        }
        println!("admit + settle: {:?}", t.elapsed() / n);
        let event = b"data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"qwen3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" the\"}}]}\n\n";
        let mut s = UsageScan::default();
        let t = Instant::now();
        for _ in 0..n {
            s.feed(black_box(event));
        }
        println!(
            "usage scan, {}-byte event without usage: {:?}",
            event.len(),
            t.elapsed() / n
        );
        let last = b"data: {\"id\":\"chatcmpl-1\",\"choices\":[],\"usage\":{\"prompt_tokens\":9000,\"completion_tokens\":400,\"prompt_tokens_details\":{\"cached_tokens\":8800}}}\n\n";
        let t = Instant::now();
        for _ in 0..n / 10 {
            s.feed(black_box(last));
        }
        println!(
            "usage scan, the event with usage: {:?}",
            t.elapsed() / (n / 10)
        );
    }
}
