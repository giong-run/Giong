//! Loss detection and congestion control (RFC 9002): the round-trip time
//! estimate, the thresholds that declare a packet lost, the probe timeout,
//! the congestion window (CUBIC, RFC 9438, or NewReno), pacing, and ECN
//! validation (RFC 9000, 13.4). The connection feeds these what the packet
//! number spaces report, and asks them how much may be in flight.
//!
//! Time comes in as an argument, never from the clock.

use std::time::{Duration, Instant};

use super::frame::Ecn;
use super::pack::Pack;

/// RFC 9002's kInitialRtt: the RTT assumed before the first sample.
pub const INITIAL_RTT: Duration = Duration::from_millis(333);
/// kGranularity: the timer granularity assumed for loss and PTO timers.
pub const GRANULARITY: Duration = Duration::from_millis(1);
/// kPacketThreshold: packets sent this many after one acknowledged mean
/// it is lost.
pub const PACKET_THRESHOLD: u64 = 3;
/// kPersistentCongestionThreshold, in PTOs.
pub const PERSISTENT_CONGESTION: u32 = 3;
/// The most a PTO backs off (2^MAX_PTO_BACKOFF times the base), so the
/// timer stays finite however long the peer is silent.
pub const MAX_PTO_BACKOFF: u32 = 16;

/// The round-trip time estimate (RFC 9002, 5).
#[derive(Clone, Copy, Debug)]
pub struct Rtt {
    pub latest: Duration,
    pub smoothed: Duration,
    pub var: Duration,
    pub min: Duration,
    /// When the first sample was taken: packets sent before it do not count
    /// toward persistent congestion (RFC 9002, 7.6.2).
    pub first_sample: Option<Instant>,
}

impl Default for Rtt {
    fn default() -> Rtt {
        Rtt {
            latest: INITIAL_RTT,
            smoothed: INITIAL_RTT,
            var: INITIAL_RTT / 2,
            min: INITIAL_RTT,
            first_sample: None,
        }
    }
}

impl Rtt {
    /// For a connection at rest ([`super::pack`]), as every `pack` here.
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let Rtt {
            latest,
            smoothed,
            var,
            min,
            first_sample,
        } = self;
        for d in [latest, smoothed, var, min] {
            p.duration(d);
        }
        p.option_instant(first_sample);
    }

    /// Takes a sample (RFC 9002, 5.3). `ack_delay` is the peer's, already
    /// decoded (zero for Initial and Handshake packets): clamped to the
    /// peer's `max_ack_delay` once the handshake is confirmed, taken as is
    /// before.
    pub fn update(
        &mut self,
        now: Instant,
        sample: Duration,
        ack_delay: Duration,
        max_ack_delay: Duration,
        confirmed: bool,
    ) {
        self.latest = sample;
        if self.first_sample.is_none() {
            self.first_sample = Some(now);
            self.min = sample;
            self.smoothed = sample;
            self.var = sample / 2;
            return;
        }
        self.min = self.min.min(sample);
        let ack_delay = if confirmed {
            ack_delay.min(max_ack_delay)
        } else {
            ack_delay
        };
        // The delay is subtracted only if what is left is not below min_rtt.
        let adjusted = if sample >= self.min + ack_delay {
            sample - ack_delay
        } else {
            sample
        };
        let diff = self.smoothed.abs_diff(adjusted);
        self.var = (self.var * 3 + diff) / 4;
        self.smoothed = (self.smoothed * 7 + adjusted) / 8;
    }

    /// The probe timeout without the peer's max_ack_delay or backoff:
    /// smoothed_rtt + max(4 * rttvar, kGranularity) (RFC 9002, 6.2.1).
    pub fn pto_base(&self) -> Duration {
        self.smoothed + (self.var * 4).max(GRANULARITY)
    }

    /// How long after a packet was sent a later acknowledgement makes it
    /// lost: 9/8 of the larger of the latest and the smoothed RTT, at
    /// least kGranularity (RFC 9002, 6.1.2).
    pub fn loss_delay(&self) -> Duration {
        (self.latest.max(self.smoothed) * 9 / 8).max(GRANULARITY)
    }
}

/// NewReno (RFC 9002, 7 and appendix B), counted in bytes.
#[derive(Clone, Debug)]
pub struct NewReno {
    max_datagram: u64,
    window: u64,
    ssthresh: u64,
    /// Bytes acknowledged in congestion avoidance since the window last
    /// grew.
    acked_in_ca: u64,
    /// Packets sent before this are part of the current recovery period.
    recovery_start: Option<Instant>,
}

impl NewReno {
    fn pack(&mut self, p: &mut Pack<'_>) {
        let NewReno {
            max_datagram,
            window,
            ssthresh,
            acked_in_ca,
            recovery_start,
        } = self;
        p.u64s([max_datagram, window, ssthresh, acked_in_ca]);
        p.option_instant(recovery_start);
    }

    pub fn new(max_datagram: usize) -> NewReno {
        let max_datagram = max_datagram as u64;
        NewReno {
            max_datagram,
            window: initial_window(max_datagram),
            ssthresh: u64::MAX,
            acked_in_ca: 0,
            recovery_start: None,
        }
    }

    /// Bytes allowed in flight.
    pub fn window(&self) -> u64 {
        self.window
    }

    pub fn in_slow_start(&self) -> bool {
        self.window < self.ssthresh
    }

    fn minimum(&self) -> u64 {
        2 * self.max_datagram
    }

    fn in_recovery(&self, sent: Instant) -> bool {
        self.recovery_start.is_some_and(|r| sent <= r)
    }

    /// A packet of `bytes`, sent at `sent`, was acknowledged. `limited`:
    /// the sender was not using the window it had (RFC 9002, 7.8), which
    /// then does not grow.
    pub fn on_ack(&mut self, sent: Instant, bytes: u64, limited: bool) {
        if self.in_recovery(sent) || limited {
            return;
        }
        if self.in_slow_start() {
            self.window += bytes;
            return;
        }
        self.acked_in_ca += bytes;
        if self.acked_in_ca >= self.window {
            self.acked_in_ca -= self.window;
            self.window += self.max_datagram;
        }
    }

    /// Packets were declared lost; the newest of them was sent at `sent`.
    /// One reduction per round trip: losses of packets sent before the
    /// current recovery period started change nothing (RFC 9002, 7.3.2).
    pub fn on_congestion(&mut self, now: Instant, sent: Instant) {
        if self.in_recovery(sent) {
            return;
        }
        self.recovery_start = Some(now);
        self.window = (self.window / 2).max(self.minimum());
        self.ssthresh = self.window;
        self.acked_in_ca = 0;
    }

    /// Persistent congestion (RFC 9002, 7.6): back to the minimum window.
    pub fn on_persistent_congestion(&mut self) {
        self.window = self.minimum();
        self.recovery_start = None;
        self.acked_in_ca = 0;
    }
}

/// CUBIC (RFC 9438): after a loss the window grows along a cubic curve
/// centred on the window where the loss happened, fast far from it and
/// slowly near it, so it fills long fat paths that NewReno's one datagram
/// per round trip takes minutes to fill. A Reno-friendly estimate keeps it
/// at least as fast as NewReno on short paths.
#[derive(Clone, Debug)]
pub struct Cubic {
    max_datagram: u64,
    window: u64,
    ssthresh: u64,
    recovery_start: Option<Instant>,
    /// The window before the last reduction, in bytes (W_max).
    w_max: f64,
    /// Time from the epoch's start until the curve reaches `w_max`.
    k: Duration,
    /// When congestion avoidance's current epoch began.
    epoch: Option<Instant>,
    /// The Reno-friendly window, in bytes (W_est).
    w_est: f64,
}

/// RFC 9438's C, in segments per second cubed.
const CUBIC_C: f64 = 0.4;
/// RFC 9438's beta_cubic: the window kept after a loss.
const CUBIC_BETA: f64 = 0.7;

impl Cubic {
    fn pack(&mut self, p: &mut Pack<'_>) {
        let Cubic {
            max_datagram,
            window,
            ssthresh,
            recovery_start,
            w_max,
            k,
            epoch,
            w_est,
        } = self;
        p.u64s([max_datagram, window, ssthresh]);
        p.option_instant(recovery_start);
        p.f64(w_max);
        p.duration(k);
        p.option_instant(epoch);
        p.f64(w_est);
    }

    pub fn new(max_datagram: usize) -> Cubic {
        let max_datagram = max_datagram as u64;
        Cubic {
            max_datagram,
            window: initial_window(max_datagram),
            ssthresh: u64::MAX,
            recovery_start: None,
            w_max: 0.0,
            k: Duration::ZERO,
            epoch: None,
            w_est: 0.0,
        }
    }

    pub fn window(&self) -> u64 {
        self.window
    }

    pub fn in_slow_start(&self) -> bool {
        self.window < self.ssthresh
    }

    fn minimum(&self) -> u64 {
        2 * self.max_datagram
    }

    fn in_recovery(&self, sent: Instant) -> bool {
        self.recovery_start.is_some_and(|r| sent <= r)
    }

    /// W_cubic(t) in bytes (RFC 9438, 4.2).
    fn w_cubic(&self, t: Duration) -> f64 {
        let seg = self.max_datagram as f64;
        let x = t.as_secs_f64() - self.k.as_secs_f64();
        (CUBIC_C * x * x * x) * seg + self.w_max
    }

    pub fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, limited: bool, rtt: &Rtt) {
        if self.in_recovery(sent) || limited {
            return;
        }
        if self.in_slow_start() {
            self.window += bytes;
            return;
        }
        let epoch = *self.epoch.get_or_insert_with(|| {
            // A new epoch without a loss behind it (slow start ended by
            // ssthresh): the curve starts flat at the current window.
            self.w_est = self.window as f64;
            if self.w_max < self.window as f64 {
                self.w_max = self.window as f64;
                self.k = Duration::ZERO;
            }
            now
        });
        let cwnd = self.window as f64;
        let seg = self.max_datagram as f64;
        // The Reno-friendly estimate (RFC 9438, 4.3).
        let alpha = 3.0 * (1.0 - CUBIC_BETA) / (1.0 + CUBIC_BETA);
        self.w_est += alpha * (bytes as f64) / cwnd * seg;
        // Where the curve will be one RTT from now, kept between the
        // current window and 1.5 times it (RFC 9438, 4.2).
        let t = now.saturating_duration_since(epoch) + rtt.smoothed;
        let target = self.w_cubic(t).clamp(cwnd, 1.5 * cwnd);
        let next = if self.w_cubic(t) < self.w_est {
            self.w_est
        } else {
            cwnd + (target - cwnd) / cwnd * bytes as f64
        };
        if next > cwnd {
            self.window = next as u64;
        }
    }

    pub fn on_congestion(&mut self, now: Instant, sent: Instant) {
        if self.in_recovery(sent) {
            return;
        }
        self.recovery_start = Some(now);
        let cwnd = self.window as f64;
        // Fast convergence (RFC 9438, 4.7): a loss below the last W_max
        // releases bandwidth for newer flows.
        self.w_max = if cwnd < self.w_max {
            cwnd * (1.0 + CUBIC_BETA) / 2.0
        } else {
            cwnd
        };
        self.window = ((cwnd * CUBIC_BETA) as u64).max(self.minimum());
        self.ssthresh = self.window;
        let seg = self.max_datagram as f64;
        let k = ((self.w_max - self.window as f64) / seg / CUBIC_C)
            .max(0.0)
            .cbrt();
        self.k = Duration::from_secs_f64(k);
        self.w_est = self.window as f64;
        self.epoch = Some(now);
    }

    pub fn on_persistent_congestion(&mut self) {
        self.window = self.minimum();
        self.recovery_start = None;
        self.epoch = None;
        self.w_max = 0.0;
    }
}

/// Which congestion controller a connection runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Congestion {
    /// RFC 9438, as Linux and quinn default to.
    #[default]
    Cubic,
    /// RFC 9002's NewReno.
    NewReno,
}

/// The congestion controller of a connection.
#[derive(Clone, Debug)]
pub enum Controller {
    Cubic(Cubic),
    NewReno(NewReno),
}

impl Controller {
    /// The kind stays the connection's configured one.
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        match self {
            Controller::Cubic(c) => c.pack(p),
            Controller::NewReno(c) => c.pack(p),
        }
    }

    pub fn new(kind: Congestion, max_datagram: usize) -> Controller {
        match kind {
            Congestion::Cubic => Controller::Cubic(Cubic::new(max_datagram)),
            Congestion::NewReno => Controller::NewReno(NewReno::new(max_datagram)),
        }
    }

    pub fn window(&self) -> u64 {
        match self {
            Controller::Cubic(c) => c.window(),
            Controller::NewReno(c) => c.window(),
        }
    }

    pub fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, limited: bool, rtt: &Rtt) {
        match self {
            Controller::Cubic(c) => c.on_ack(now, sent, bytes, limited, rtt),
            Controller::NewReno(c) => c.on_ack(sent, bytes, limited),
        }
    }

    pub fn on_congestion(&mut self, now: Instant, sent: Instant) {
        match self {
            Controller::Cubic(c) => c.on_congestion(now, sent),
            Controller::NewReno(c) => c.on_congestion(now, sent),
        }
    }

    pub fn on_persistent_congestion(&mut self) {
        match self {
            Controller::Cubic(c) => c.on_persistent_congestion(),
            Controller::NewReno(c) => c.on_persistent_congestion(),
        }
    }
}

/// Pacing (RFC 9002, 7.7): a token bucket that spreads a window over a
/// round trip instead of sending it in one burst, at 5/4 of
/// window / smoothed_rtt so that pacing alone never holds the window back.
/// A burst is what the rate sends in a timer's granularity (1 ms), between
/// [`PACING_BURST`] and [`PACING_MAX_BURST`] datagrams: on a short path a
/// whole window may go at once, since a timer could not space it finer.
#[derive(Clone, Debug)]
pub struct Pacer {
    tokens: u64,
    last: Option<Instant>,
}

/// The smallest burst the pacer lets out at once, in datagrams.
pub const PACING_BURST: u64 = 10;
/// The largest, in datagrams.
pub const PACING_MAX_BURST: u64 = 256;
/// The shortest RTT pacing assumes, so the rate stays finite.
const PACING_MIN_RTT: Duration = Duration::from_micros(1);

impl Pacer {
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let Pacer { tokens, last } = self;
        p.u64(tokens);
        p.option_instant(last);
    }

    pub fn new() -> Pacer {
        Pacer {
            tokens: 0,
            last: None,
        }
    }

    fn capacity(window: u64, rtt: Duration, max_datagram: u64) -> u64 {
        let per_tick = (window as u128 * GRANULARITY.as_nanos() / rtt.as_nanos()) as u64;
        per_tick
            .clamp(PACING_BURST * max_datagram, PACING_MAX_BURST * max_datagram)
            .min(window)
            .max(max_datagram)
    }

    fn refill(&mut self, now: Instant, window: u64, rtt: Duration, max_datagram: u64) {
        let rtt = rtt.max(PACING_MIN_RTT);
        let cap = Pacer::capacity(window, rtt, max_datagram);
        let Some(last) = self.last else {
            self.tokens = cap;
            self.last = Some(now);
            return;
        };
        let elapsed = now.saturating_duration_since(last);
        // window * 5/4 per RTT.
        let add = (window as u128 * 5 * elapsed.as_nanos()) / (4 * rtt.as_nanos());
        if add > 0 {
            self.tokens = (self.tokens as u128 + add).min(cap as u128) as u64;
            self.last = Some(now);
        }
    }

    /// When a datagram of `size` may go: `None` now, else the time.
    pub fn delay(
        &mut self,
        now: Instant,
        size: u64,
        window: u64,
        rtt: Duration,
        max_datagram: u64,
    ) -> Option<Instant> {
        // Enough left: no need for the refill's divisions (the bucket is
        // capped, so refilling later gives the same tokens).
        if self.tokens >= size && self.last.is_some() {
            return None;
        }
        self.refill(now, window, rtt, max_datagram);
        if self.tokens >= size {
            return None;
        }
        let missing = (size - self.tokens) as u128;
        let rtt = rtt.max(PACING_MIN_RTT);
        let nanos = (missing * 4 * rtt.as_nanos()).div_ceil(window.max(1) as u128 * 5);
        Some(now + Duration::from_nanos(nanos.min(u64::MAX as u128) as u64))
    }

    pub fn on_sent(&mut self, size: u64) {
        self.tokens = self.tokens.saturating_sub(size);
    }
}

impl Default for Pacer {
    fn default() -> Pacer {
        Pacer::new()
    }
}

/// min(10 * max_datagram, max(14720, 2 * max_datagram)) (RFC 9002, 7.2).
pub fn initial_window(max_datagram: u64) -> u64 {
    (10 * max_datagram).min(14_720.max(2 * max_datagram))
}

/// The probe timeout of a space: `base` (with the peer's max_ack_delay for
/// application data once the handshake is confirmed) doubled per PTO that
/// fired without an acknowledgement, up to [`MAX_PTO_BACKOFF`].
pub fn pto(base: Duration, count: u32) -> Duration {
    base * (1u32 << count.min(MAX_PTO_BACKOFF))
}

/// Whether the lost ack-eliciting packets, sent between `first` and
/// `last`, span long enough for persistent congestion: longer than three
/// PTOs (with max_ack_delay), and all sent after the first RTT sample.
/// The RFC also asks that no packet sent between them was acknowledged;
/// the caller passes only a run of consecutive lost packets.
pub fn persistent_congestion(
    rtt: &Rtt,
    max_ack_delay: Duration,
    first: Instant,
    last: Instant,
) -> bool {
    let Some(sample) = rtt.first_sample else {
        return false;
    };
    if first < sample {
        return false;
    }
    let period = (rtt.pto_base() + max_ack_delay) * PERSISTENT_CONGESTION;
    last.saturating_duration_since(first) > period
}

/// The ECN field of an IP packet (RFC 3168, 5): the two low bits of the
/// IPv4 TOS or IPv6 Traffic Class byte. Not-ECT is `None` where one is
/// taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EcnCodepoint {
    Ect0,
    Ect1,
    Ce,
}

impl EcnCodepoint {
    /// From the TOS or Traffic Class byte; `None` for Not-ECT.
    pub fn from_bits(tos: u8) -> Option<EcnCodepoint> {
        match tos & 0b11 {
            0b10 => Some(EcnCodepoint::Ect0),
            0b01 => Some(EcnCodepoint::Ect1),
            0b11 => Some(EcnCodepoint::Ce),
            _ => None,
        }
    }

    /// The two bits to set in the TOS or Traffic Class byte.
    pub fn bits(self) -> u8 {
        match self {
            EcnCodepoint::Ect0 => 0b10,
            EcnCodepoint::Ect1 => 0b01,
            EcnCodepoint::Ce => 0b11,
        }
    }
}

/// Datagrams marked ECT(0) before validation waits for an answer (RFC
/// 9000, 13.4.2: "the first ten outgoing packets").
pub const ECN_TESTING: u32 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EcnPhase {
    /// Marking the first [`ECN_TESTING`] datagrams.
    Testing,
    /// Not marking, waiting for an ACK of a marked packet.
    Unknown,
    /// The path and the peer pass the marks on: every datagram is marked.
    Capable,
    /// Turned off, or the path or the peer got the marks wrong: nothing is
    /// marked and CE counts are ignored.
    Failed,
}

/// ECN validation on a path (RFC 9000, 13.4.2): marks the first datagrams
/// ECT(0), checks the counts the peer reports against the marked packets
/// they acknowledge, and keeps marking only if they add up. A CE count
/// that goes up is a congestion event (RFC 9002, 7.1).
#[derive(Clone, Debug)]
pub struct EcnValidation {
    phase: EcnPhase,
    tested: u32,
    /// Packets marked before validation succeeded, and those of them
    /// declared lost: all of them lost means the marks are dropped.
    unvalidated: u64,
    unvalidated_lost: u64,
    /// Packets sent marked, per space: the peer cannot count more.
    sent: [u64; 3],
    /// The counts the peer last reported, per space.
    reported: [Ecn; 3],
}

impl EcnValidation {
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let EcnValidation {
            phase,
            tested,
            unvalidated,
            unvalidated_lost,
            sent,
            reported,
        } = self;
        const PHASES: [EcnPhase; 4] = [
            EcnPhase::Testing,
            EcnPhase::Unknown,
            EcnPhase::Capable,
            EcnPhase::Failed,
        ];
        let mut at = PHASES.iter().position(|x| x == phase).expect("one of them");
        p.usize(&mut at);
        *phase = PHASES[at];
        p.u32(tested);
        p.u64s([unvalidated, unvalidated_lost]);
        for (sent, Ecn { ect0, ect1, ce }) in sent.iter_mut().zip(reported) {
            p.u64s([sent, ect0, ect1, ce]);
        }
    }

    pub fn new(enabled: bool) -> EcnValidation {
        EcnValidation {
            phase: if enabled {
                EcnPhase::Testing
            } else {
                EcnPhase::Failed
            },
            tested: 0,
            unvalidated: 0,
            unvalidated_lost: 0,
            sent: [0; 3],
            reported: [Ecn::default(); 3],
        }
    }

    /// Whether the next datagram may be marked ECT(0).
    pub fn may_mark(&self) -> bool {
        matches!(self.phase, EcnPhase::Testing | EcnPhase::Capable)
    }

    pub fn is_capable(&self) -> bool {
        self.phase == EcnPhase::Capable
    }

    pub fn is_failed(&self) -> bool {
        self.phase == EcnPhase::Failed
    }

    /// A datagram went out marked. Only an ack-eliciting one counts as a
    /// test: an ACK-only datagram may never be answered, nor declared lost.
    pub fn on_datagram_marked(&mut self, eliciting: bool) {
        if self.phase == EcnPhase::Testing && eliciting {
            self.tested += 1;
            if self.tested >= ECN_TESTING {
                self.phase = EcnPhase::Unknown;
            }
        }
    }

    /// A PTO fired: testing stops, and marking waits for an answer to a
    /// marked packet, so probes go unmarked on a path that drops marks.
    pub fn on_pto(&mut self) {
        if self.phase == EcnPhase::Testing {
            self.phase = EcnPhase::Unknown;
        }
    }

    /// A packet of `space` went out marked.
    pub fn on_packet_marked(&mut self, space: usize) {
        self.sent[space] += 1;
        if self.phase != EcnPhase::Capable {
            self.unvalidated += 1;
        }
    }

    /// A marked packet was declared lost.
    pub fn on_marked_lost(&mut self) {
        if matches!(self.phase, EcnPhase::Testing | EcnPhase::Unknown) {
            self.unvalidated_lost += 1;
            if self.phase == EcnPhase::Unknown && self.unvalidated_lost >= self.unvalidated {
                self.phase = EcnPhase::Failed;
            }
        }
    }

    /// An ACK frame of `space` that raised the largest acknowledged packet
    /// number (older ones are not compared, RFC 9000 13.4.2.1), newly
    /// acknowledging `marked` packets sent ECT(0), with the ECN `counts` it
    /// carried. Returns whether CE went up: a congestion event.
    pub fn on_ack(&mut self, space: usize, marked: u64, counts: Option<Ecn>) -> bool {
        if self.phase == EcnPhase::Failed {
            return false;
        }
        let Some(c) = counts else {
            // Marked packets acknowledged without counts: the peer or the
            // path does not do ECN.
            if marked > 0 {
                self.phase = EcnPhase::Failed;
            }
            return false;
        };
        let old = self.reported[space];
        let valid = c.ect0 >= old.ect0
            && c.ce >= old.ce
            // Only ECT(0) is sent: an ECT(1) count means remarking.
            && c.ect1 == 0
            && c.ect0.saturating_add(c.ce) <= self.sent[space]
            && (c.ect0 - old.ect0) + (c.ce - old.ce) >= marked;
        if !valid {
            self.phase = EcnPhase::Failed;
            return false;
        }
        self.reported[space] = c;
        if marked > 0 {
            self.phase = EcnPhase::Capable;
        }
        c.ce > old.ce
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn the_first_sample_sets_the_estimate() {
        let t = Instant::now();
        let mut r = Rtt::default();
        assert_eq!(r.pto_base(), INITIAL_RTT + INITIAL_RTT * 2);
        r.update(t, 100 * MS, 10 * MS, 25 * MS, false);
        assert_eq!((r.smoothed, r.var, r.min), (100 * MS, 50 * MS, 100 * MS));
        assert_eq!(r.pto_base(), 300 * MS);
    }

    #[test]
    fn later_samples_smooth_and_subtract_the_ack_delay() {
        let t = Instant::now();
        let mut r = Rtt::default();
        r.update(t, 100 * MS, Duration::ZERO, 25 * MS, true);
        // 140 ms with 40 ms of ack delay, clamped to max_ack_delay 25 ms
        // once confirmed: adjusted 115 ms.
        r.update(t, 140 * MS, 40 * MS, 25 * MS, true);
        assert_eq!(r.latest, 140 * MS);
        assert_eq!(r.smoothed, (100 * MS * 7 + 115 * MS) / 8);
        assert_eq!(r.var, (50 * MS * 3 + 15 * MS) / 4);
        // A delay that would take the sample below min_rtt is not taken.
        r.update(t, 101 * MS, 20 * MS, 25 * MS, true);
        assert_eq!(r.min, 100 * MS);
        assert!(r.smoothed > 100 * MS);
    }

    #[test]
    fn the_loss_delay_is_nine_eighths_of_the_larger_rtt() {
        let mut r = Rtt::default();
        r.update(Instant::now(), 80 * MS, Duration::ZERO, 25 * MS, false);
        assert_eq!(r.loss_delay(), 90 * MS);
        r.latest = 160 * MS;
        assert_eq!(r.loss_delay(), 180 * MS);
        r.latest = Duration::from_micros(10);
        r.smoothed = Duration::from_micros(10);
        assert_eq!(r.loss_delay(), GRANULARITY);
    }

    #[test]
    fn newreno_grows_halves_once_per_round_and_bottoms_out() {
        let t0 = Instant::now();
        let mut c = NewReno::new(1200);
        assert_eq!(c.window(), 12_000);
        c.on_ack(t0, 1200, false);
        assert_eq!(c.window(), 13_200, "slow start adds what was acked");
        c.on_ack(t0, 1200, true);
        assert_eq!(c.window(), 13_200, "an app-limited ack does not grow it");
        let t1 = t0 + 10 * MS;
        c.on_congestion(t1, t0);
        assert_eq!(c.window(), 6_600);
        assert!(!c.in_slow_start());
        // A second loss of a packet sent before recovery started: no cut.
        c.on_congestion(t1 + MS, t0 + 5 * MS);
        assert_eq!(c.window(), 6_600);
        // Acks of packets from before recovery do not grow it either.
        c.on_ack(t0, 1200, false);
        assert_eq!(c.window(), 6_600);
        // Congestion avoidance: one datagram per window acknowledged.
        let t2 = t1 + MS;
        for _ in 0..5 {
            c.on_ack(t2, 1200, false);
        }
        assert_eq!(c.window(), 6_600);
        c.on_ack(t2, 1200, false);
        assert_eq!(c.window(), 7_800);
        c.on_persistent_congestion();
        assert_eq!(c.window(), 2_400);
        c.on_congestion(t2 + 10 * MS, t2 + 5 * MS);
        assert_eq!(c.window(), 2_400, "never below two datagrams");
    }

    #[test]
    fn pto_backs_off_and_stays_finite() {
        assert_eq!(pto(100 * MS, 0), 100 * MS);
        assert_eq!(pto(100 * MS, 3), 800 * MS);
        assert_eq!(pto(MS, 100), MS * (1 << MAX_PTO_BACKOFF));
    }

    #[test]
    fn persistent_congestion_needs_a_sample_and_three_ptos() {
        let t = Instant::now();
        let mut r = Rtt::default();
        assert!(!persistent_congestion(&r, 25 * MS, t, t + 10_000 * MS));
        r.update(t, 100 * MS, Duration::ZERO, 25 * MS, false);
        // pto_base 300 ms + 25 ms, times 3: 975 ms.
        assert!(!persistent_congestion(&r, 25 * MS, t, t + 975 * MS));
        assert!(persistent_congestion(&r, 25 * MS, t, t + 976 * MS));
        // Packets sent before the first sample do not count.
        assert!(!persistent_congestion(&r, 25 * MS, t - MS, t + 2000 * MS));
    }

    #[test]
    fn cubic_cuts_to_seven_tenths_and_grows_back_along_the_curve() {
        let t0 = Instant::now();
        let mut r = Rtt::default();
        r.update(t0, 50 * MS, Duration::ZERO, 25 * MS, true);
        let mut c = Cubic::new(1200);
        // Slow start to 120 kB, then a loss.
        while c.window() < 120_000 {
            c.on_ack(t0, t0, 1200, false, &r);
        }
        let w = c.window();
        let t1 = t0 + 10 * MS;
        c.on_congestion(t1, t0);
        assert_eq!(c.window(), (w as f64 * 0.7) as u64);
        assert!(!c.in_slow_start());
        // Growth over the next seconds: fast at first, slower near W_max,
        // and back past it after K.
        let mut t = t1 + MS;
        let mut prev = c.window();
        let mut sent = t;
        for _ in 0..4000 {
            t += MS;
            sent += MS;
            c.on_ack(t, sent, 1200, false, &r);
            assert!(c.window() >= prev);
            prev = c.window();
        }
        assert!(c.window() as f64 > w as f64 * 0.95, "{} of {w}", c.window());
        // A second loss below W_max: fast convergence lowers W_max.
        let before = c.w_max;
        c.on_congestion(t + MS, t);
        assert!(c.w_max <= before.max(c.window() as f64 / 0.7));
        c.on_persistent_congestion();
        assert_eq!(c.window(), 2_400);
    }

    #[test]
    fn cubic_grows_like_reno_where_the_curve_is_flat() {
        // Right after a loss the curve is below W_est: the window grows by
        // alpha = 3(1 - 0.7)/(1 + 0.7), about 0.53 datagrams per window
        // acknowledged (RFC 9438, 4.3).
        let t0 = Instant::now();
        let mut r = Rtt::default();
        r.update(t0, MS, Duration::ZERO, 25 * MS, true);
        let mut c = Cubic::new(1200);
        c.window = 1_200_000;
        c.ssthresh = 0;
        c.w_max = 1_200_000.0;
        c.on_congestion(t0, t0);
        let w0 = c.window();
        assert_eq!(w0, 840_000);
        let mut acked = 0;
        let t = t0 + MS;
        while acked < w0 {
            c.on_ack(t, t, 1200, false, &r);
            acked += 1200;
        }
        let grew = (c.window() - w0) as f64 / 1200.0;
        assert!((0.45..0.62).contains(&grew), "{grew} datagrams");
    }

    #[test]
    fn the_pacer_spreads_a_window_over_a_round_trip() {
        let t0 = Instant::now();
        let mut p = Pacer::new();
        let (w, rtt, d) = (120_000, 100 * MS, 1200);
        // A burst of ten datagrams at once.
        for _ in 0..10 {
            assert_eq!(p.delay(t0, d, w, rtt, d), None);
            p.on_sent(d);
        }
        let next = p.delay(t0, d, w, rtt, d).expect("paced");
        // 1200 bytes at 1.5 MB/s (120 kB * 5/4 per 100 ms): 0.8 ms.
        assert_eq!(next - t0, Duration::from_micros(800));
        assert_eq!(p.delay(next, d, w, rtt, d), None);
        // Idle refills up to the burst only.
        p.on_sent(d);
        let later = next + Duration::from_secs(10);
        for _ in 0..10 {
            assert_eq!(p.delay(later, d, w, rtt, d), None);
            p.on_sent(d);
        }
        assert!(p.delay(later, d, w, rtt, d).is_some());
    }

    fn counts(ect0: u64, ce: u64) -> Option<Ecn> {
        Some(Ecn { ect0, ect1: 0, ce })
    }

    #[test]
    fn ecn_validates_on_counts_that_add_up_and_reports_ce() {
        let mut e = EcnValidation::new(true);
        for _ in 0..ECN_TESTING {
            assert!(e.may_mark());
            e.on_datagram_marked(true);
            e.on_packet_marked(2);
        }
        // Testing is over: nothing marked until an answer comes.
        assert!(!e.may_mark());
        assert!(!e.on_ack(2, 4, counts(4, 0)));
        assert!(e.is_capable() && e.may_mark());
        // Two more acknowledged, one of them CE: congestion.
        assert!(e.on_ack(2, 2, counts(5, 1)));
        // The same counts again: nothing new.
        assert!(!e.on_ack(2, 0, counts(5, 1)));
        assert!(e.is_capable());
    }

    #[test]
    fn ecn_fails_on_bleaching_remarking_and_lost_marks() {
        let marked = |e: &mut EcnValidation, n| {
            for _ in 0..n {
                e.on_datagram_marked(true);
                e.on_packet_marked(2);
            }
        };
        // Marks bleached: no counts in the ACK.
        let mut e = EcnValidation::new(true);
        marked(&mut e, 3);
        assert!(!e.on_ack(2, 3, None));
        assert!(e.is_failed() && !e.may_mark());
        // ACKs of unmarked packets without counts change nothing.
        let mut e = EcnValidation::new(true);
        assert!(!e.on_ack(2, 0, None));
        assert!(e.may_mark());
        // Remarked to ECT(1).
        let mut e = EcnValidation::new(true);
        marked(&mut e, 3);
        e.on_ack(
            2,
            3,
            Some(Ecn {
                ect0: 0,
                ect1: 3,
                ce: 0,
            }),
        );
        assert!(e.is_failed());
        // Fewer counted than acknowledged.
        let mut e = EcnValidation::new(true);
        marked(&mut e, 3);
        e.on_ack(2, 3, counts(2, 0));
        assert!(e.is_failed());
        // More counted than ever sent.
        let mut e = EcnValidation::new(true);
        marked(&mut e, 3);
        e.on_ack(2, 3, counts(4, 0));
        assert!(e.is_failed());
        // Counts going down.
        let mut e = EcnValidation::new(true);
        marked(&mut e, 4);
        e.on_ack(2, 2, counts(2, 0));
        assert!(e.is_capable());
        e.on_ack(2, 1, counts(1, 0));
        assert!(e.is_failed());
        // A failed path ignores CE.
        assert!(!e.on_ack(2, 1, counts(3, 1)));
        // Every marked packet lost once testing is over.
        let mut e = EcnValidation::new(true);
        marked(&mut e, ECN_TESTING);
        for _ in 0..ECN_TESTING {
            assert!(!e.is_failed());
            e.on_marked_lost();
        }
        assert!(e.is_failed());
        // Turned off.
        assert!(!EcnValidation::new(false).may_mark());
    }

    #[test]
    fn ecn_testing_counts_answerable_datagrams_and_stops_on_a_pto() {
        // ACK-only datagrams are never answered: they do not end testing.
        let mut e = EcnValidation::new(true);
        for _ in 0..ECN_TESTING * 2 {
            e.on_datagram_marked(false);
            e.on_packet_marked(2);
        }
        assert!(e.may_mark());
        // A PTO: the probes go unmarked until a marked packet is answered.
        e.on_pto();
        assert!(!e.may_mark() && !e.is_failed());
        assert!(!e.on_ack(2, 1, counts(1, 0)));
        assert!(e.is_capable() && e.may_mark());
        // Once validated, a PTO changes nothing.
        e.on_pto();
        assert!(e.is_capable() && e.may_mark());
        // A PTO, then every marked packet lost: the path drops marks.
        let mut e = EcnValidation::new(true);
        for _ in 0..3 {
            e.on_datagram_marked(true);
            e.on_packet_marked(0);
        }
        e.on_pto();
        for _ in 0..3 {
            e.on_marked_lost();
        }
        assert!(e.is_failed());
    }

    #[test]
    fn ecn_codepoints_round_trip() {
        for c in [EcnCodepoint::Ect0, EcnCodepoint::Ect1, EcnCodepoint::Ce] {
            assert_eq!(EcnCodepoint::from_bits(c.bits() | 0xb8), Some(c));
        }
        assert_eq!(EcnCodepoint::from_bits(0xb8), None);
    }
}
