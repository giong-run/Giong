//! Loss detection and congestion control (RFC 9002): the round-trip time
//! estimate, the thresholds that declare a packet lost, the probe timeout,
//! the congestion window (CUBIC, RFC 9438, or NewReno), pacing, and ECN
//! validation (RFC 9000, 13.4). The connection feeds these what the packet
//! number spaces report, and asks them how much may be in flight.
//!
//! Time comes in as an argument, never from the clock.

use std::time::{Duration, Instant};

use super::frame::{Ack, Ecn};
use super::pack::Pack;
use super::space::SpaceId;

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
    /// The next sample sets `min` anew.
    min_stale: bool,
    /// What there is was measured across a probe timeout
    /// ([`Rtt::update_across_timeout`]): the next sample sets all anew.
    unsure: bool,
}

impl Default for Rtt {
    fn default() -> Rtt {
        Rtt {
            latest: INITIAL_RTT,
            smoothed: INITIAL_RTT,
            var: INITIAL_RTT / 2,
            min: INITIAL_RTT,
            first_sample: None,
            min_stale: false,
            unsure: false,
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
            min_stale,
            unsure,
        } = self;
        for d in [latest, smoothed, var, min] {
            p.duration(d);
        }
        p.option_instant(first_sample);
        p.flags([min_stale, unsure]);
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
        if self.first_sample.is_none() || self.unsure {
            self.set(now, sample);
            return;
        }
        self.min = if self.min_stale {
            sample
        } else {
            self.min.min(sample)
        };
        self.min_stale = false;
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

    fn set(&mut self, now: Instant, sample: Duration) {
        self.first_sample.get_or_insert(now);
        self.unsure = false;
        self.latest = sample;
        self.min = sample;
        self.smoothed = sample;
        self.var = sample / 2;
    }

    /// Takes a sample of a packet that a probe timeout came after. `None`: it
    /// is a sample like any other, as there is an estimate without a timeout
    /// in it. Else whether it said anything new.
    ///
    /// The first ACK was probably lost, and this one came when the peer's own
    /// timeout sent it again: a second on a path of a millisecond. Taken as it
    /// is, the next timeout would be three seconds away and double from there.
    /// So the time that the peer says it held the ACK counts here, also of an
    /// Initial packet (which RFC 9002, 5.3 allows), and the next sample that
    /// no timeout came in between of sets the estimate anew.
    ///
    /// That sample has to come, though the estimate may be far too short: the
    /// peer said too much, or the path is another one by now. Where every ACK
    /// comes after a timeout, one that says nothing new may not end the backoff,
    /// so that a timeout is longer than the path soon (Karn's algorithm).
    pub fn update_across_timeout(
        &mut self,
        now: Instant,
        sample: Duration,
        ack_delay: Duration,
    ) -> Option<bool> {
        let first = self.first_sample.is_none();
        if !first && !self.unsure {
            return None;
        }
        let sample = sample
            .saturating_sub(ack_delay)
            .max(GRANULARITY.min(sample));
        let better = first || sample < self.smoothed;
        if better {
            self.set(now, sample);
        }
        self.unsure = true;
        Some(better)
    }

    /// After persistent congestion the shortest round trip is measured
    /// again: the path may be another one now (RFC 9002, 5.2).
    pub fn renew_min(&mut self) {
        self.min_stale = true;
    }

    /// Whether packets wait in a queue on the path: the round trip is longer
    /// than the shortest one by as much as ends slow start in HyStart++.
    pub fn queued(&self) -> bool {
        self.smoothed >= self.min + queue_thresh(self.min)
    }

    /// The probe timeout without the peer's max_ack_delay or backoff:
    /// smoothed_rtt + max(4 * rttvar, kGranularity) (RFC 9002, 6.2.1).
    pub fn pto_base(&self) -> Duration {
        self.smoothed + (self.var * 4).max(GRANULARITY)
    }

    /// How long after a packet was sent a later acknowledgement makes it
    /// lost: so many eighths of the larger of the latest and the smoothed
    /// RTT ([`Reordering::time_threshold`]), at least kGranularity (RFC 9002,
    /// 6.1.2).
    pub fn loss_delay(&self, eighths: u32) -> Duration {
        (self.latest.max(self.smoothed) * eighths / 8).max(GRANULARITY)
    }
}

/// HyStart++ (RFC 9406): ends the first slow start when the round trip
/// grows, before the queue at the bottleneck overflows. Plain slow start
/// learns the path's limit only by losing up to a window of packets. Later
/// slow starts know a threshold to end at and are plain ones (RFC 9406,
/// 4.3), so it is put back to its start when the first one ends.
#[derive(Clone, Copy, Debug)]
pub struct HyStart {
    /// The round ends when a packet of this number or above is acknowledged.
    round_end: u64,
    /// The shortest round trip of the last round and of this one.
    last_min: Option<Duration>,
    min: Option<Duration>,
    samples: u32,
    /// Conservative slow start: the round trip it began at, and the rounds
    /// spent in it.
    css: Option<(Duration, u32)>,
}

/// RFC 9406, 4.3: how much longer the round trip must get, at least and at
/// most, and the part of it in between.
const HYSTART_MIN_THRESH: Duration = Duration::from_millis(4);
const HYSTART_MAX_THRESH: Duration = Duration::from_millis(16);
const HYSTART_DIVISOR: u32 = 8;

/// How much longer than `rtt` a round trip is with a queue on the path.
fn queue_thresh(rtt: Duration) -> Duration {
    (rtt / HYSTART_DIVISOR).clamp(HYSTART_MIN_THRESH, HYSTART_MAX_THRESH)
}
/// Samples a round needs before it says anything.
const HYSTART_SAMPLES: u32 = 8;
/// Conservative slow start grows this many times slower, and turns into
/// congestion avoidance after this many rounds.
const CSS_GROWTH_DIVISOR: u64 = 4;
const CSS_ROUNDS: u32 = 5;

impl HyStart {
    fn pack(&mut self, p: &mut Pack<'_>) {
        let HyStart {
            round_end,
            last_min,
            min,
            samples,
            css,
        } = self;
        p.u64(round_end);
        for v in [last_min, min] {
            p.option(v, Duration::ZERO, Pack::duration);
        }
        p.u32(samples);
        p.option(css, (Duration::ZERO, 0), |p, (at, rounds)| {
            p.duration(at);
            p.u32(rounds);
        });
    }

    fn new() -> HyStart {
        HyStart {
            round_end: 0,
            last_min: None,
            min: None,
            samples: 0,
            css: None,
        }
    }

    /// An ACK gave the RTT `sample`; `largest` is the highest packet it
    /// acknowledged and `next` the number the next packet sent gets.
    /// Returns whether slow start is over.
    fn on_sample(&mut self, sample: Duration, largest: u64, next: u64) -> bool {
        if largest >= self.round_end {
            self.round_end = next;
            self.last_min = self.min.take();
            self.samples = 0;
            if let Some((_, rounds)) = &mut self.css {
                *rounds += 1;
                if *rounds >= CSS_ROUNDS {
                    return true;
                }
            }
        }
        let min = self.min.map_or(sample, |m| m.min(sample));
        self.min = Some(min);
        self.samples += 1;
        if self.samples < HYSTART_SAMPLES {
            return false;
        }
        match (self.css, self.last_min) {
            // The round trip came back down: it was no queue.
            (Some((at, _)), _) if min < at => self.css = None,
            (None, Some(last)) if min >= last + queue_thresh(last) => {
                self.css = Some((min, 0));
            }
            _ => {}
        }
        false
    }

    /// What `bytes` acknowledged add to the window.
    fn growth(&self, bytes: u64) -> u64 {
        match self.css {
            Some(_) => bytes / CSS_GROWTH_DIVISOR,
            None => bytes,
        }
    }
}

/// NewReno (RFC 9002, 7 and appendix B), counted in bytes.
#[derive(Clone, Debug)]
pub struct NewReno {
    max_datagram: u64,
    window: u64,
    ssthresh: u64,
    hystart: HyStart,
    /// Bytes acknowledged in congestion avoidance since the window last
    /// grew.
    acked_in_ca: u64,
    /// Packets sent before this are of the flight the window was made
    /// smaller for. One sent at it is not, unlike in the RFC's pseudocode
    /// (9002, B.5: `sent_time <= congestion_recovery_start_time`): it left
    /// after the loss was found, by the same reading of the clock, and one
    /// sent during the recovery period ends it (7.3.2).
    recovery_start: Option<Instant>,
}

impl NewReno {
    fn pack(&mut self, p: &mut Pack<'_>) {
        let NewReno {
            max_datagram,
            window,
            ssthresh,
            hystart,
            acked_in_ca,
            recovery_start,
        } = self;
        p.u64s([max_datagram, window, ssthresh, acked_in_ca]);
        p.option_instant(recovery_start);
        hystart.pack(p);
    }

    pub fn new(max_datagram: usize) -> NewReno {
        let max_datagram = max_datagram as u64;
        NewReno {
            max_datagram,
            window: initial_window(max_datagram),
            ssthresh: u64::MAX,
            hystart: HyStart::new(),
            acked_in_ca: 0,
            recovery_start: None,
        }
    }

    /// See [`Controller::on_mtu`].
    pub fn on_mtu(&mut self, max_datagram: usize) {
        self.max_datagram = max_datagram as u64;
        self.window = self.window.max(self.minimum());
    }

    /// See [`Controller::on_sample`].
    pub fn on_sample(&mut self, sample: Duration, largest: u64, next: u64) {
        if self.ssthresh == u64::MAX && self.hystart.on_sample(sample, largest, next) {
            self.ssthresh = self.window;
            self.hystart = HyStart::new();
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
        self.recovery_start.is_some_and(|r| sent < r)
    }

    /// A packet of `bytes`, sent at `sent`, was acknowledged. `limited`:
    /// the sender was not using the window it had (RFC 9002, 7.8), which
    /// then does not grow.
    pub fn on_ack(&mut self, sent: Instant, bytes: u64, limited: bool) {
        if self.in_recovery(sent) || limited {
            return;
        }
        if self.in_slow_start() {
            self.window += self.hystart.growth(bytes);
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
    /// Returns whether this was one.
    pub fn on_congestion(&mut self, now: Instant, sent: Instant) -> bool {
        if self.in_recovery(sent) {
            return false;
        }
        self.recovery_start = Some(now);
        self.hystart = HyStart::new();
        self.window = (self.window / 2).max(self.minimum());
        self.ssthresh = self.window;
        self.acked_in_ca = 0;
        true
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
    hystart: HyStart,
    /// See [`NewReno`].
    recovery_start: Option<Instant>,
    /// The window before the last reduction, in bytes (W_max).
    w_max: f64,
    /// Time from the epoch's start until the curve reaches `w_max`.
    k: Duration,
    /// When congestion avoidance's current epoch began, moved on by the
    /// time the sender did not use its window since.
    epoch: Option<Instant>,
    /// Since when it does not.
    idle_since: Option<Instant>,
    /// The Reno-friendly window, in bytes (W_est).
    w_est: f64,
    /// The window just before the last reduction (cwnd_prior): W_max
    /// without fast convergence.
    w_prior: f64,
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
            hystart,
            recovery_start,
            w_max,
            k,
            epoch,
            idle_since,
            w_est,
            w_prior,
        } = self;
        p.u64s([max_datagram, window, ssthresh]);
        hystart.pack(p);
        for at in [recovery_start, epoch, idle_since] {
            p.option_instant(at);
        }
        p.duration(k);
        for w in [w_max, w_est, w_prior] {
            p.f64(w);
        }
    }

    pub fn new(max_datagram: usize) -> Cubic {
        let max_datagram = max_datagram as u64;
        Cubic {
            max_datagram,
            window: initial_window(max_datagram),
            ssthresh: u64::MAX,
            hystart: HyStart::new(),
            recovery_start: None,
            w_max: 0.0,
            k: Duration::ZERO,
            epoch: None,
            idle_since: None,
            w_est: 0.0,
            w_prior: 0.0,
        }
    }

    /// See [`Controller::on_mtu`].
    pub fn on_mtu(&mut self, max_datagram: usize) {
        self.max_datagram = max_datagram as u64;
        self.window = self.window.max(self.minimum());
    }

    /// See [`Controller::on_sample`].
    pub fn on_sample(&mut self, sample: Duration, largest: u64, next: u64) {
        if self.ssthresh == u64::MAX && self.hystart.on_sample(sample, largest, next) {
            self.ssthresh = self.window;
            self.hystart = HyStart::new();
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
        self.recovery_start.is_some_and(|r| sent < r)
    }

    /// W_cubic(t) in bytes (RFC 9438, 4.2).
    fn w_cubic(&self, t: Duration) -> f64 {
        let seg = self.max_datagram as f64;
        let x = t.as_secs_f64() - self.k.as_secs_f64();
        (CUBIC_C * x * x * x) * seg + self.w_max
    }

    pub fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, limited: bool, rtt: &Rtt) {
        if limited {
            self.on_out_of_data(now);
            return;
        }
        self.on_window_used(now);
        if self.in_recovery(sent) {
            return;
        }
        if self.in_slow_start() {
            self.window += self.hystart.growth(bytes);
            return;
        }
        let epoch = *self.epoch.get_or_insert_with(|| {
            // A new epoch without a loss behind it (slow start ended by
            // ssthresh): the curve starts flat at the current window.
            self.w_est = self.window as f64;
            self.w_prior = self.window as f64;
            if self.w_max < self.window as f64 {
                self.w_max = self.window as f64;
                self.k = Duration::ZERO;
            }
            now
        });
        let cwnd = self.window as f64;
        let seg = self.max_datagram as f64;
        // The Reno-friendly estimate (RFC 9438, 4.3): slower than NewReno
        // to make up for the smaller cut, until it is back where the cut
        // was made. The RFC has it grow by alpha segments a round trip: alpha
        // times what is acknowledged, over the window. Only whole datagrams
        // of the window can be sent and acknowledged, so it is divided by
        // those: by the bytes, which the RFC allows too, the part of a
        // datagram left over takes a tenth off alpha with a window of five.
        let alpha = if self.w_est < self.w_prior {
            3.0 * (1.0 - CUBIC_BETA) / (1.0 + CUBIC_BETA)
        } else {
            1.0
        };
        self.w_est += alpha * (bytes as f64) / (cwnd / seg).floor();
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

    /// See [`Controller::on_out_of_data`].
    pub fn on_out_of_data(&mut self, now: Instant) {
        self.idle_since.get_or_insert(now);
    }

    /// See [`Controller::on_window_used`].
    pub fn on_window_used(&mut self, now: Instant) {
        if let (Some(since), Some(epoch)) = (self.idle_since.take(), &mut self.epoch) {
            *epoch += now.saturating_duration_since(since.max(*epoch));
        }
    }

    /// See [`NewReno::on_congestion`].
    pub fn on_congestion(&mut self, now: Instant, sent: Instant) -> bool {
        if self.in_recovery(sent) {
            return false;
        }
        self.recovery_start = Some(now);
        self.hystart = HyStart::new();
        let cwnd = self.window as f64;
        self.w_prior = cwnd;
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
        self.idle_since = None;
        true
    }

    pub fn on_persistent_congestion(&mut self) {
        self.window = self.minimum();
        self.recovery_start = None;
        self.epoch = None;
        self.idle_since = None;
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

    /// The sender uses less than its window from here on. CUBIC's curve
    /// stands still until it uses it again, or the first loss-free burst
    /// after a quiet minute would find it grown by a minute (RFC 9438, 4.2
    /// and 5.8).
    pub fn on_out_of_data(&mut self, now: Instant) {
        if let Controller::Cubic(c) = self {
            c.on_out_of_data(now);
        }
    }

    /// The window or the pacer holds data back: the sender uses its window
    /// again.
    pub fn on_window_used(&mut self, now: Instant) {
        if let Controller::Cubic(c) = self {
            c.on_window_used(now);
        }
    }

    /// The path carries datagrams of `max_datagram` bytes now: the unit the
    /// window grows by, and half the least it can be. Left at the size the
    /// connection started with, a path found to carry more would grow its
    /// window slower than its share.
    pub fn on_mtu(&mut self, max_datagram: usize) {
        match self {
            Controller::Cubic(c) => c.on_mtu(max_datagram),
            Controller::NewReno(c) => c.on_mtu(max_datagram),
        }
    }

    /// An ACK gave the RTT `sample` while the sender used all of its
    /// window: `largest` is the highest packet it acknowledged and `next`
    /// the number the next packet sent gets ([`HyStart`]).
    pub fn on_sample(&mut self, sample: Duration, largest: u64, next: u64) {
        match self {
            Controller::Cubic(c) => c.on_sample(sample, largest, next),
            Controller::NewReno(c) => c.on_sample(sample, largest, next),
        }
    }

    /// Packets were lost or marked, the newest of them sent at `sent`.
    /// Returns whether the window was made smaller for it.
    pub fn on_congestion(&mut self, now: Instant, sent: Instant) -> bool {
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

/// How many packets declared lost are waited for: with more than this under
/// way at a time, the reduction of the window stands.
const MAX_LATE: usize = 64;

/// How often a path may become more patient, and so how many reductions of
/// the window are taken back on it at most.
const MAX_PATIENCE: u32 = 3;

/// What to do about packets that others overtake. One that is acknowledged
/// after it was declared lost was only late. Then packets are given up later
/// on this path (RFC 9002, 6.1.1 and 6.1.2), and once all those that the
/// window was made smaller for have turned up, it is what it was before
/// (RFC 9438, 4.9.2).
///
/// An ACK is no proof, though: a peer can wait until the data of a lost
/// packet came again and then acknowledge the packet too, and it knows a
/// number that was left out by the data, which has no hole there. If that
/// always brought the window back, such a peer would switch congestion
/// control off. So a reduction is taken back only if the path became more
/// patient for it, `MAX_PATIENCE` times. A path that reorders by no more
/// than the last step allows needs no more than that.
#[derive(Clone, Debug, Default)]
pub struct Reordering {
    /// The steps taken, which only another path takes back.
    patience: u32,
    undo: Option<Box<Undo>>,
}

/// The last reduction of the window for lost packets.
#[derive(Clone, Debug)]
struct Undo {
    /// The controller just before.
    before: Controller,
    /// What is acknowledged after this comes too late.
    until: Instant,
    space: SpaceId,
    /// The packets lost then and since that are not acknowledged, lowest
    /// first.
    lost: Vec<u64>,
    /// Whether one was, for which the path became more patient.
    late: bool,
}

impl Reordering {
    /// Whether the last reduction stands from `now` on.
    pub fn is_settled(&self, now: Instant) -> bool {
        self.undo.as_ref().is_none_or(|u| now > u.until)
    }

    #[cfg(test)]
    pub fn may_undo(&self) -> bool {
        self.undo.is_some()
    }

    /// That of a connection at rest ([`Reordering::is_settled`]).
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let Reordering { patience, undo: _ } = self;
        p.u32(patience);
    }

    /// kPacketThreshold on this path: 3, 12, 48 or 192.
    pub fn packet_threshold(&self) -> u64 {
        PACKET_THRESHOLD << (2 * self.patience)
    }

    /// kTimeThreshold on this path, in eighths: 9/8, 5/4 or 3/2. No more, since
    /// a flow that finds its losses later leaves less to the others.
    pub fn time_threshold(&self) -> u32 {
        8 + (1 << self.patience.min(2))
    }

    /// This without what may be taken back, to keep with a path that is left.
    pub fn settled(&self) -> Reordering {
        Reordering {
            patience: self.patience,
            undo: None,
        }
    }

    /// The last reduction stands, whatever arrives.
    pub fn no_undo(&mut self) {
        self.undo = None;
    }

    /// The packets `lost` of `space` were declared lost, lowest first.
    /// `before` is the controller as it was, if that made the window smaller,
    /// which is final after `until`.
    pub fn on_lost(
        &mut self,
        space: SpaceId,
        lost: impl Iterator<Item = u64>,
        before: Option<Controller>,
        until: Instant,
    ) {
        if let Some(before) = before {
            self.undo = (self.patience < MAX_PATIENCE).then(|| {
                Box::new(Undo {
                    before,
                    until,
                    space,
                    lost: Vec::new(),
                    late: false,
                })
            });
        }
        if let Some(undo) = &mut self.undo {
            undo.lost.extend(lost);
            if undo.space != space || undo.lost.len() > MAX_LATE {
                self.undo = None;
            }
        }
    }

    /// An ACK came. Returns the controller to go back to if with it all that
    /// was lost has arrived.
    pub fn on_ack(&mut self, now: Instant, space: SpaceId, ack: &Ack<'_>) -> Option<Controller> {
        let undo = self.undo.as_mut()?;
        if now > undo.until {
            self.undo = None;
            return None;
        }
        let first = *undo.lost.first()?;
        if undo.space != space {
            return None;
        }
        for range in ack.ranges().take_while(|r| *r.end() >= first) {
            let from = undo.lost.partition_point(|pn| pn < range.start());
            let to = undo.lost.partition_point(|pn| pn <= range.end());
            if undo.lost.drain(from..to).next().is_some() && !undo.late {
                undo.late = true;
                self.patience += 1;
            }
        }
        if !undo.lost.is_empty() {
            return None;
        }
        self.undo.take().map(|u| u.before)
    }
}

/// Pacing (RFC 9002, 7.7): a token bucket that spreads a window over a
/// round trip instead of sending it in one burst, at 5/4 of
/// window / smoothed_rtt so that pacing alone never holds the window back.
/// A burst is what the rate sends in `PACING_INTERVAL`, between
/// [`PACING_BURST`] and [`PACING_MAX_BURST`] datagrams: on a short path a
/// whole window may go at once, since a timer could not space it finer.
#[derive(Clone, Debug)]
pub struct Pacer {
    tokens: u64,
    /// Beside those: see [`waited`](Self::waited).
    due: u64,
    /// The bucket ran empty, and nothing goes before a [`batch`](Self::batch)
    /// is in it.
    empty: bool,
    last: Option<Instant>,
}

/// What the bucket holds, as time at the pacing rate: two ticks of a
/// millisecond timer. One tick's worth is lost to every timer that fires a
/// little late, which holds a fast path below its window.
const PACING_INTERVAL: Duration = Duration::from_millis(2);
/// What it lets out at once after it was empty, as time at the pacing rate:
/// half the bucket, so that a timer that fires late loses nothing.
const PACING_BATCH: Duration = Duration::from_millis(1);
/// And no more than this part of a round trip: on a path of 5 ms a wait of
/// one would lengthen a transfer by 3%.
const PACING_BATCH_RTT: u32 = 32;
/// The smallest burst the pacer lets out at once, in datagrams.
pub const PACING_BURST: u64 = 10;
/// The largest, in datagrams.
pub const PACING_MAX_BURST: u64 = 256;
/// The shortest RTT pacing assumes, so the rate stays finite.
const PACING_MIN_RTT: Duration = Duration::from_micros(1);

impl Pacer {
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        // Nothing is due: see `catches_up`.
        let Pacer {
            tokens,
            due: _,
            empty,
            last,
        } = self;
        p.u64(tokens);
        p.flags([empty]);
        p.option_instant(last);
    }

    pub fn new() -> Pacer {
        Pacer {
            tokens: 0,
            due: 0,
            empty: false,
            last: None,
        }
    }

    fn capacity(window: u64, rtt: Duration, max_datagram: u64) -> u64 {
        let per_tick = window as u128 * PACING_INTERVAL.as_nanos() / rtt.as_nanos();
        (per_tick as u64)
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

    /// What goes at once after the bucket was empty: the datagrams of `size`
    /// that the rate sends in `PACING_BATCH` or the 32nd part of a round
    /// trip, and at least one. A timer for each datagram of a fast path would
    /// cost a wake-up and a system call for each.
    fn batch(size: u64, window: u64, rtt: Duration, max_datagram: u64) -> u64 {
        let wait = PACING_BATCH.min(rtt / PACING_BATCH_RTT);
        let sent = window as u128 * 5 * wait.as_nanos() / (4 * rtt.as_nanos());
        let most = Pacer::capacity(window, rtt, max_datagram);
        ((sent.min(most as u128) as u64) / size * size).max(size)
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
        if (self.tokens >= size && !self.empty || self.due >= size) && self.last.is_some() {
            return None;
        }
        self.refill(now, window, rtt, max_datagram);
        let rtt = rtt.max(PACING_MIN_RTT);
        let enough = if self.empty || self.tokens < size {
            Pacer::batch(size, window, rtt, max_datagram)
        } else {
            size
        };
        self.empty = self.tokens < enough;
        if !self.empty {
            return None;
        }
        let missing = (enough - self.tokens) as u128;
        let nanos = (missing * 4 * rtt.as_nanos()).div_ceil(window.max(1) as u128 * 5);
        Some(now + Duration::from_nanos(nanos.min(u64::MAX as u128) as u64))
    }

    pub fn on_sent(&mut self, size: u64) {
        if self.due >= size {
            self.due -= size;
        } else {
            self.tokens = self.tokens.saturating_sub(size);
        }
    }

    /// The connection was held back for `waited` by something else: what
    /// would have gone meanwhile may go now, beside what the bucket holds. A
    /// connection held back by the pacer and then by the socket would get no
    /// further than one bucket each time there is room. Taken back with a
    /// time of zero.
    pub fn waited(&mut self, waited: Duration, window: u64, rtt: Duration) {
        let rtt = rtt.max(PACING_MIN_RTT).as_nanos();
        let due = u128::from(window) * 5 * waited.as_nanos() / (4 * rtt);
        self.due = due.min(window.into()) as u64;
    }

    /// Whether something is left of what [`waited`](Self::waited) gave.
    pub fn catches_up(&self) -> bool {
        self.due > 0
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
/// The RFC also asks that no packet sent between them was acknowledged,
/// which is for the caller to see to.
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
        p.count(&mut at);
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

    /// The validation for another path: `known` if it is one validated
    /// before, from the start if not. The counts go on in either case, as
    /// the peer's do: they are per packet number space, not per path (RFC
    /// 9000, 13.4.2.1).
    pub fn move_to(&mut self, known: Option<EcnValidation>, enabled: bool) {
        let (sent, reported) = (self.sent, self.reported);
        *self = known.unwrap_or_else(|| EcnValidation::new(enabled));
        (self.sent, self.reported) = (sent, reported);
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
    /// acknowledging `marked` packets sent ECT(0), `here` of them on the
    /// path in use, with the ECN `counts` it carried. Returns whether CE
    /// went up: a congestion event.
    pub fn on_ack(&mut self, space: usize, marked: u64, here: u64, counts: Option<Ecn>) -> bool {
        if self.phase == EcnPhase::Failed {
            return false;
        }
        let Some(c) = counts else {
            // Marked packets acknowledged without counts: the peer or the
            // path does not do ECN.
            if here > 0 {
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
        if here > 0 {
            self.phase = EcnPhase::Capable;
        }
        c.ce > old.ce
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::frame;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_sample_across_a_timeout_holds_until_a_better_one() {
        let (mut r, t) = (Rtt::default(), Instant::now());
        // Sent again after a second, as the peer says.
        assert_eq!(r.update_across_timeout(t, 1020 * MS, 1000 * MS), Some(true));
        assert_eq!((r.smoothed, r.var, r.min), (20 * MS, 10 * MS, 20 * MS));
        // A longer one of that kind says nothing new, a shorter one does.
        assert_eq!(
            r.update_across_timeout(t, 3000 * MS, Duration::ZERO),
            Some(false)
        );
        assert_eq!(r.smoothed, 20 * MS);
        assert_eq!(r.update_across_timeout(t, 1015 * MS, 1000 * MS), Some(true));
        assert_eq!(r.smoothed, 15 * MS);
        r.update(t, 40 * MS, 25 * MS, 25 * MS, true);
        assert_eq!((r.smoothed, r.var, r.min), (40 * MS, 20 * MS, 40 * MS));
        // From then on it is a sample like others.
        assert_eq!(r.update_across_timeout(t, 1000 * MS, 900 * MS), None);
        assert_eq!(r.smoothed, 40 * MS);

        // A peer cannot say that the path takes no time.
        let mut r = Rtt::default();
        r.update_across_timeout(t, 1000 * MS, Duration::MAX);
        assert_eq!(r.smoothed, GRANULARITY);
        // One that does not say how long it held the ACK is believed.
        let mut r = Rtt::default();
        r.update_across_timeout(t, 1000 * MS, Duration::ZERO);
        assert_eq!(r.smoothed, 1000 * MS);
    }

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
        assert_eq!(r.loss_delay(9), 90 * MS);
        r.latest = 160 * MS;
        assert_eq!(r.loss_delay(9), 180 * MS);
        r.latest = Duration::from_micros(10);
        r.smoothed = Duration::from_micros(10);
        assert_eq!(r.loss_delay(9), GRANULARITY);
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

    /// Rounds of `rtts` milliseconds, 40 ACKs of two packets in each;
    /// returns the round after which slow start was over, and whether the
    /// growth had slowed down before.
    fn slow_start(rtts: &[u32]) -> (Option<usize>, bool) {
        let t = Instant::now();
        let mut r = Rtt::default();
        let mut c = Controller::new(Congestion::Cubic, 1200);
        let (mut acked, mut slowed) = (0, false);
        for (i, &rtt) in rtts.iter().enumerate() {
            let next = acked + 81;
            for _ in 0..40 {
                acked += 2;
                c.on_sample(rtt * MS, acked, next);
                r.update(t, rtt * MS, Duration::ZERO, 25 * MS, true);
                let Controller::Cubic(cubic) = &c else {
                    unreachable!()
                };
                if !cubic.in_slow_start() {
                    return (Some(i), slowed);
                }
                let was = c.window();
                c.on_ack(t, t, 2400, false, &r);
                slowed |= c.window() - was < 2400;
            }
        }
        (None, slowed)
    }

    #[test]
    fn slow_start_ends_when_the_round_trip_grows_and_stays_longer() {
        // A path that does not queue: never.
        assert_eq!(slow_start(&[50; 20]), (None, false));
        // Jitter below an eighth of the round trip, and at least 4 ms, is
        // not a queue.
        assert_eq!(slow_start(&[20, 23, 20, 23, 21, 23]), (None, false));
        // A queue builds: slower growth in the round that shows it, and
        // congestion avoidance five rounds on.
        let queue = [50, 50, 57, 64, 70, 80, 90, 100, 110];
        assert_eq!(slow_start(&queue), (Some(7), true));
        // The round trip comes back down: slow start goes on.
        assert_eq!(slow_start(&[50, 57, 50, 50, 50, 50, 50, 50]), (None, true));
        // Too few samples in a round say nothing.
        let mut h = HyStart::new();
        for (pn, rtt) in [(1, 50), (2, 50), (3, 90), (4, 90), (5, 130), (6, 130)] {
            assert!(!h.on_sample(rtt * MS, pn, pn + 2));
            assert!(h.css.is_none());
        }
    }

    /// HyStart++ is for the first slow start (RFC 9406, 4.3): the one after
    /// persistent congestion doubles the window every round trip, however
    /// the first one ended.
    #[test]
    fn slow_start_after_persistent_congestion_doubles_the_window() {
        let t = Instant::now();
        let mut r = Rtt::default();
        r.update(t, 50 * MS, Duration::ZERO, 25 * MS, true);
        let slow = |c: &Controller| match c {
            Controller::Cubic(c) => c.in_slow_start(),
            Controller::NewReno(c) => c.in_slow_start(),
        };
        // A window acknowledged in datagrams of 1,200 bytes, `rtt` after
        // it was sent.
        let round = |c: &mut Controller, pn: &mut u64, now: Instant, rtt: Duration| {
            let n = c.window() / 1200;
            let next = *pn + n;
            for _ in 0..n {
                c.on_sample(rtt, *pn, next);
                c.on_ack(now, now - MS, 1200, false, &r);
                *pn += 1;
            }
        };
        for kind in [Congestion::Cubic, Congestion::NewReno] {
            for (how, queue) in [
                ("a loss", &[50, 50, 50, 57, 64][..]),
                (
                    "a round trip that grew",
                    &[50, 50, 50, 57, 64, 70, 80, 90, 100],
                ),
            ] {
                let mut c = Controller::new(kind, 1200);
                let (mut pn, mut now) = (0, t);
                for &rtt in queue {
                    now += rtt * MS;
                    round(&mut c, &mut pn, now, rtt * MS);
                }
                assert_eq!(slow(&c), how == "a loss");
                // The path goes dead for a while, then comes back.
                let before = c.window();
                now += Duration::from_secs(2);
                c.on_congestion(now, now - Duration::from_secs(1));
                c.on_persistent_congestion();
                assert!(slow(&c) && c.window() == 2400);
                let mut rounds = 0;
                while slow(&c) {
                    now += 50 * MS;
                    round(&mut c, &mut pn, now, 50 * MS);
                    rounds += 1;
                }
                let doublings = (c.window() as f64 / 2400.0).log2().ceil() as u32;
                assert!(
                    rounds <= doublings + 1,
                    "{kind:?}, first slow start ended by {how}: {rounds} round trips from 2400 \
                     to {} bytes ({before} before), {doublings} doublings",
                    c.window()
                );
            }
        }
    }

    #[test]
    fn a_larger_datagram_grows_the_window_faster() {
        let t = Instant::now();
        let mut r = Rtt::default();
        r.update(t, 50 * MS, Duration::ZERO, 25 * MS, true);
        for kind in [Congestion::Cubic, Congestion::NewReno] {
            let mut grown = Vec::new();
            for mtu in [1200, 1452] {
                let mut c = Controller::new(kind, 1200);
                c.on_mtu(mtu);
                c.on_congestion(t, t);
                let was = c.window();
                // Ten windows acknowledged, one a round trip.
                for i in 1..=10 {
                    let (now, mut left) = (t + i * 50 * MS, c.window());
                    while left > 0 {
                        let n = left.min(mtu as u64);
                        c.on_ack(now, now, n, false, &r);
                        left -= n;
                    }
                }
                grown.push((c.window() - was) as f64);
            }
            let ratio = grown[1] / grown[0];
            assert!((1.1..1.35).contains(&ratio), "{kind:?}: {ratio}");
        }
    }

    #[test]
    fn the_curve_stands_still_while_the_window_is_not_used() {
        let t = Instant::now();
        let mut r = Rtt::default();
        r.update(t, 50 * MS, Duration::ZERO, 25 * MS, true);
        let run = |pause: Duration| {
            let mut c = Cubic::new(1200);
            c.window = 1_200_000;
            c.on_congestion(t, t);
            for i in 1..=10 {
                c.on_ack(t + i * 50 * MS, t + i * 50 * MS, 12_000, false, &r);
            }
            // The application pauses: one last ACK with nothing to send.
            let quiet = t + 550 * MS;
            c.on_ack(quiet, quiet, 1200, true, &r);
            let back = quiet + pause;
            for i in 1..=10 {
                c.on_ack(back + i * 50 * MS, back + i * 50 * MS, 12_000, false, &r);
            }
            c.window()
        };
        assert_eq!(run(Duration::ZERO), run(Duration::from_secs(60)));
    }

    /// RFC 9438, 4.3: once the Reno-friendly estimate is back at the window
    /// where the loss was, it grows as fast as NewReno, a datagram per
    /// window.
    #[test]
    fn cubic_is_as_fast_as_newreno_on_short_paths() {
        let t = Instant::now();
        let mut r = Rtt::default();
        r.update(t, 10 * MS, Duration::ZERO, 25 * MS, true);
        let mut c = Cubic::new(1200);
        c.on_congestion(t, t);
        assert_eq!(c.window(), 8400);
        let mut now = t;
        let mut windows = Vec::new();
        for _ in 0..40 {
            now += 10 * MS;
            let w = c.window();
            for _ in 0..w.div_ceil(1200) {
                c.on_ack(now, now, 1200, false, &r);
            }
            windows.push(c.window());
        }
        let back = windows.iter().position(|&w| w >= 12_000).unwrap();
        let grown = windows[back + 10] - windows[back];
        assert!(
            (11_000..14_500).contains(&grown),
            "{grown} in ten round trips"
        );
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
        // Something else held it back for 8 ms: ten more.
        p.waited(8 * MS, w, rtt);
        for _ in 0..10 {
            assert_eq!(p.delay(later, d, w, rtt, d), None);
            p.on_sent(d);
        }
        assert!(p.delay(later, d, w, rtt, d).is_some());
        // What is left of that does not stay, and no wait is worth more than
        // a window.
        p.waited(8 * MS, w, rtt);
        p.waited(Duration::ZERO, w, rtt);
        assert!(p.delay(later, d, w, rtt, d).is_some());
        p.waited(Duration::MAX, w, Duration::ZERO);
        assert_eq!(p.due, w);
    }

    /// 200 Mbit/s over 100 ms: a datagram every 58 us. A sender woken for each
    /// makes a system call for each, and so does one that lets what has come
    /// together go whenever an ACK arrives.
    #[test]
    fn a_fast_path_is_paced_in_batches() {
        let t0 = Instant::now();
        let mut p = Pacer::new();
        let (w, rtt, d) = (2_000_000, 100 * MS, 1200);
        let mut burst = |now| {
            let mut n = 0;
            loop {
                match p.delay(now, d, w, rtt, d) {
                    None => p.on_sent(d),
                    Some(t) => return (n, t),
                }
                n += 1;
            }
        };
        let (n, next) = burst(t0);
        assert_eq!(n, 40_000 / d);
        // 25 bytes in a microsecond: 20 datagrams in 0.96 ms, less the 400
        // bytes that are left.
        assert_eq!(next - t0, Duration::from_micros(944));
        // An ACK before that lets nothing out and moves nothing.
        assert_eq!(burst(t0 + MS / 2), (0, next));
        assert_eq!(burst(next).0, 20);
        // The rate is what it was.
        let (mut now, mut sent) = (next, 0);
        while now < next + rtt {
            let (n, t) = burst(now);
            (now, sent) = (t, sent + n);
        }
        assert!(
            (w * 122 / 100..w * 128 / 100).contains(&(sent * d)),
            "{sent}"
        );
        // On a short path 1 ms is too long: 1.25 windows a round trip, for a
        // 32nd of one.
        assert_eq!(Pacer::batch(d, 960_000, 5 * MS, d), 37_500 / d * d);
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
        assert!(!e.on_ack(2, 4, 4, counts(4, 0)));
        assert!(e.is_capable() && e.may_mark());
        // Two more acknowledged, one of them CE: congestion.
        assert!(e.on_ack(2, 2, 2, counts(5, 1)));
        // The same counts again: nothing new.
        assert!(!e.on_ack(2, 0, 0, counts(5, 1)));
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
        assert!(!e.on_ack(2, 3, 3, None));
        assert!(e.is_failed() && !e.may_mark());
        // ACKs of unmarked packets without counts change nothing.
        let mut e = EcnValidation::new(true);
        assert!(!e.on_ack(2, 0, 0, None));
        assert!(e.may_mark());
        // Remarked to ECT(1).
        let mut e = EcnValidation::new(true);
        marked(&mut e, 3);
        e.on_ack(
            2,
            3,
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
        e.on_ack(2, 3, 3, counts(2, 0));
        assert!(e.is_failed());
        // More counted than ever sent.
        let mut e = EcnValidation::new(true);
        marked(&mut e, 3);
        e.on_ack(2, 3, 3, counts(4, 0));
        assert!(e.is_failed());
        // One count going down while the other makes up for it, and a mark
        // that turned into ECT(1) while the rest adds up.
        for (ect0, ect1, ce) in [(1, 0, 3), (4, 0, 0), (3, 1, 1)] {
            e = EcnValidation::new(true);
            marked(&mut e, 4);
            assert!(e.on_ack(2, 3, 3, counts(2, 1)));
            assert!(e.is_capable());
            assert!(!e.on_ack(2, 1, 1, Some(Ecn { ect0, ect1, ce })));
            assert!(e.is_failed(), "{ect0}, {ect1}, {ce}");
        }
        // A failed path ignores CE.
        assert!(!e.on_ack(2, 1, 1, counts(3, 1)));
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
        assert!(!e.on_ack(2, 1, 1, counts(1, 0)));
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

    /// However often packets are late, others are given up after 192 later
    /// ones or 3/2 round trips, no more than 64 are waited for, and those of
    /// another space do not count.
    #[test]
    fn what_late_packets_change_is_bounded() {
        let now = Instant::now();
        // An ACK of 0 to 1,000.
        let ack = [0x02, 0x43, 0xe8, 0, 0, 0x43, 0xe8];
        let Ok((frame::Frame::Ack(ack), _)) = frame::parse(&ack) else {
            panic!("not an ACK frame");
        };
        let (data, other) = (SpaceId::Data, SpaceId::Handshake);
        let before = || Some(Controller::new(Congestion::Cubic, 1200));
        let mut r = Reordering::default();
        r.on_lost(data, 0..65, before(), now);
        assert!(r.on_ack(now, data, &ack).is_none());
        r.on_lost(data, 0..1, before(), now);
        assert!(r.on_ack(now, other, &ack).is_none());
        r.on_lost(other, 1..2, None, now);
        assert!(r.on_ack(now, data, &ack).is_none());
        for (packets, eighths) in [(3, 9), (12, 10), (48, 12), (192, 12), (192, 12)] {
            assert_eq!(
                (r.packet_threshold(), r.time_threshold()),
                (packets, eighths)
            );
            r.on_lost(data, 0..64, before(), now);
            assert_eq!(r.on_ack(now, data, &ack).is_some(), packets < 192);
        }
    }
}
