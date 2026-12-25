//! Path MTU discovery (RFC 9000 14.3, DPLPMTUD of RFC 8899): datagrams
//! start at 1,200 bytes, which every QUIC path carries, and padded PING
//! probes search upward for the largest size the path carries, up to the
//! limit set locally and the peer's max_udp_payload_size. A probe that is
//! acknowledged raises the size; one lost three times lowers the search's
//! ceiling. Lost probes are not a sign of congestion (RFC 9000, 14.4).
//!
//! A path may also get narrower: the route changes to a tunnel, and every
//! full datagram is dropped from then on without a word, while small ones
//! pass (a black hole, RFC 8899, 4.3). Losses of nothing but large
//! datagrams, a few times in a row with only smaller ones acknowledged in
//! between, put the size back to 1,200 bytes, and the search starts over
//! after a while.

use std::num::NonZeroU16;
use std::time::{Duration, Instant};

use super::pack::Pack;

/// The search stops when the bounds are this close: a few bytes more per
/// datagram are not worth more probes.
const DONE_WITHIN: u16 = 20;
/// A size is given up after this many probes of it were lost.
const MAX_FAILS: u8 = 3;
/// This many times in a row only large datagrams were lost: a black hole.
const BLACK_HOLE: u8 = 3;
/// The next search after a black hole, as quinn-proto waits.
const AFTER_BLACK_HOLE: Duration = Duration::from_secs(60);
/// The next search after one that ended below the most there could be
/// (PMTU_RAISE_TIMER of RFC 8899, 5.1.1).
const RAISE: Duration = Duration::from_secs(600);

/// Sizes of UDP payloads, so 16 bits do.
#[derive(Clone, Debug)]
pub struct MtuSearch {
    /// The size every path carries.
    base: u16,
    /// The largest size confirmed: what datagrams are built to.
    current: u16,
    /// The smallest size not yet known to fail.
    high: u16,
    /// The most this side and the peer allow: `high` of a new search.
    limit: u16,
    /// The probe in flight, by size.
    in_flight: Option<NonZeroU16>,
    /// Probes of the next candidate lost in a row.
    fails: u8,
    /// Losses in a row that say the path got narrower.
    suspicions: u8,
    /// Whether a probe has been sent yet (the first one tries `high`).
    started: bool,
    /// The smallest datagram above `base` lost with those suspicions.
    lost: u16,
    /// Whether a smaller one was acknowledged since the last suspicion.
    smaller_passed: bool,
    /// No probe before this; then the search starts over.
    again: Option<Instant>,
}

fn size16(size: usize) -> u16 {
    u16::try_from(size).unwrap_or(u16::MAX)
}

impl MtuSearch {
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let MtuSearch {
            base,
            current,
            high,
            limit,
            in_flight,
            fails,
            suspicions,
            started,
            lost,
            smaller_passed,
            again,
        } = self;
        for size in [base, current, high, limit, lost] {
            p.u16(size);
        }
        p.option(in_flight, NonZeroU16::MIN, |p, size| {
            let mut n = size.get();
            p.u16(&mut n);
            *size = NonZeroU16::new(n).expect("not zero before");
        });
        p.u8(fails);
        p.u8(suspicions);
        p.flags([started, smaller_passed]);
        p.option_instant(again);
    }

    /// `base` is the size every datagram may have (1,200 for QUIC v1),
    /// `max` the largest the local side will try.
    pub fn new(base: usize, max: usize) -> MtuSearch {
        let (base, max) = (size16(base), size16(max.max(base)));
        MtuSearch {
            base,
            current: base,
            high: max,
            limit: max,
            in_flight: None,
            fails: 0,
            suspicions: 0,
            started: false,
            lost: u16::MAX,
            smaller_passed: false,
            again: None,
        }
    }

    pub fn current(&self) -> usize {
        self.current.into()
    }

    /// The peer's max_udp_payload_size caps the search.
    pub fn set_peer_max(&mut self, max: u64) {
        let max = u16::try_from(max).unwrap_or(u16::MAX);
        self.limit = self.limit.min(max).max(self.base);
        self.high = self.high.min(max).max(self.current);
    }

    pub fn is_done(&self) -> bool {
        self.high - self.current < DONE_WITHIN
    }

    /// The size of the next probe, if one is due: none while one is in
    /// flight or once the search is done. The first probe tries the
    /// ceiling (most paths carry it); the rest bisect.
    pub fn next_probe(&mut self, now: Instant) -> Option<usize> {
        if self.in_flight.is_some() {
            return None;
        }
        if let Some(again) = self.again {
            if now < again {
                return None;
            }
            self.again = None;
            self.high = self.limit;
            self.started = false;
            self.fails = 0;
        }
        if self.is_done() {
            if self.started && self.high == self.limit && self.current < self.limit {
                // The ceiling was lost, but not often enough to give it up.
                return Some(self.high.into());
            }
            if self.limit - self.current >= DONE_WITHIN {
                self.again = Some(now + RAISE);
            }
            return None;
        }
        Some(usize::from(if self.started {
            self.current + (self.high - self.current).div_ceil(2)
        } else {
            self.high
        }))
    }

    pub fn on_probe_sent(&mut self, size: usize) {
        self.in_flight = NonZeroU16::new(size16(size));
        self.started = true;
    }

    pub fn on_probe_acked(&mut self, size: usize) {
        if self.in_flight == NonZeroU16::new(size16(size)) {
            self.in_flight = None;
        }
        self.fails = 0;
        self.on_acked(size);
        self.current = self.current.max(size16(size)).min(self.high);
    }

    pub fn on_probe_lost(&mut self, size: usize) {
        if self.in_flight != NonZeroU16::new(size16(size)) {
            return;
        }
        self.in_flight = None;
        self.fails += 1;
        if self.fails >= MAX_FAILS {
            self.fails = 0;
            self.high = (size16(size) - 1).max(self.current);
        }
    }

    /// The probe under way is not waited for any more: the path is left,
    /// maybe for good. If it is acknowledged after all, that still counts.
    pub fn forget_probe(&mut self) {
        self.in_flight = None;
    }

    /// A datagram of `size` bytes was acknowledged: the path carries it,
    /// and every smaller one.
    pub fn on_acked(&mut self, size: usize) {
        if size >= self.lost.into() {
            self.lost = u16::MAX;
            self.suspicions = 0;
        } else {
            self.smaller_passed = true;
        }
    }

    /// Datagrams were declared lost together, `smallest` bytes the
    /// smallest of them. Returns whether that makes the path a black hole
    /// for the size in use, which is then the one every path carries.
    ///
    /// The packets of one flight can be declared lost one after another, and
    /// losses with nothing acknowledged in between say no more than one of
    /// them: only what is smaller and arrives tells a black hole from a path
    /// that lost a few packets in a row.
    pub fn on_lost(&mut self, now: Instant, smallest: usize) -> bool {
        let smallest = size16(smallest);
        if smallest <= self.base {
            // Small ones are lost too: congestion, or a path gone dead.
            return false;
        }
        self.lost = self.lost.min(smallest);
        if self.suspicions > 0 && !self.smaller_passed {
            return false;
        }
        self.smaller_passed = false;
        self.suspicions += 1;
        if self.suspicions < BLACK_HOLE {
            return false;
        }
        self.suspicions = 0;
        self.lost = u16::MAX;
        self.current = self.base;
        self.in_flight = None;
        self.again = Some(now + AFTER_BLACK_HOLE);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the search against a path that carries `path` bytes.
    fn search(max: usize, path: usize) -> (usize, usize) {
        let mut m = MtuSearch::new(1200, max);
        let mut probes = 0;
        let now = Instant::now();
        while let Some(size) = m.next_probe(now) {
            probes += 1;
            assert!(probes < 100);
            m.on_probe_sent(size);
            if size <= path {
                m.on_probe_acked(size);
            } else {
                m.on_probe_lost(size);
            }
        }
        (m.current(), probes)
    }

    #[test]
    fn the_search_finds_the_path_mtu_within_twenty_bytes() {
        // Ethernet: the first probe, at the ceiling, is acknowledged.
        assert_eq!(search(1452, 1500), (1452, 1));
        for path in [1200, 1280, 1350, 1400, 1451] {
            let (found, probes) = search(1452, path);
            assert!(
                found <= path && path - found < DONE_WITHIN.into(),
                "{path}: {found}"
            );
            // Three losses per ceiling given up, a handful of halvings.
            assert!(probes < 30, "{path}: {probes} probes");
        }
    }

    /// The first probe is of the ceiling. Lost once, on a path that loses a
    /// packet now and then, it says little: the search found the sizes below
    /// it and stopped at 1,437 bytes for good.
    #[test]
    fn a_ceiling_lost_once_is_tried_again() {
        let now = Instant::now();
        for lost in 1..=usize::from(MAX_FAILS) {
            let mut m = MtuSearch::new(1200, 1452);
            let mut ceiling = 0;
            while let Some(size) = m.next_probe(now) {
                m.on_probe_sent(size);
                ceiling += usize::from(size == 1452);
                if size == 1452 && ceiling <= lost {
                    m.on_probe_lost(size);
                } else {
                    m.on_probe_acked(size);
                }
            }
            assert_eq!(m.current(), 1452, "the ceiling lost {lost} times");
            assert_eq!(ceiling, lost + 1);
        }
        // Nor for ever: it is given up as every size is.
        let (found, probes) = search(1452, 1451);
        assert!((1437..=1451).contains(&found) && probes < 12, "{probes}");
    }

    #[test]
    fn the_peer_caps_the_search_and_late_answers_change_nothing() {
        let now = Instant::now();
        let mut m = MtuSearch::new(1200, 9000);
        m.set_peer_max(1350);
        assert_eq!(m.next_probe(now), Some(1350));
        m.on_probe_sent(1350);
        assert_eq!(m.next_probe(now), None, "one probe at a time");
        // A loss of something else is not this probe's.
        m.on_probe_lost(1300);
        assert_eq!(m.next_probe(now), None);
        m.on_probe_acked(1350);
        assert_eq!(m.current(), 1350);
        assert!(m.is_done());
        // A peer limit below the base changes nothing.
        let mut m = MtuSearch::new(1200, 1452);
        m.set_peer_max(1000);
        assert_eq!(m.current(), 1200);
        assert!(m.is_done());
    }

    #[test]
    fn a_black_hole_puts_the_size_back_and_the_search_starts_over() {
        let now = Instant::now();
        let mut m = MtuSearch::new(1200, 1452);
        m.on_probe_sent(1452);
        m.on_probe_acked(1452);
        // Losses with full datagrams acknowledged in between, or small
        // ones lost as well: congestion.
        for _ in 0..10 {
            assert!(!m.on_lost(now, 1452));
            assert!(!m.on_lost(now, 1452));
            m.on_acked(1452);
            assert!(!m.on_lost(now, 80));
        }
        assert_eq!(m.current(), 1452);
        // Smaller ones acknowledged say nothing about the large.
        assert!(!m.on_lost(now, 1400));
        m.on_acked(1300);
        assert!(!m.on_lost(now, 1452));
        m.on_acked(1300);
        assert!(m.on_lost(now, 1452));
        assert_eq!(m.current(), 1200);
        assert_eq!(m.next_probe(now), None);
        assert_eq!(m.next_probe(now + AFTER_BLACK_HOLE), Some(1452));
    }

    /// Losses of one flight are declared one by one where the time threshold
    /// finds them. A path that loses 5% at random took that for a black hole
    /// once in 14 transfers of 4 MiB, and then sent small datagrams for a
    /// minute.
    #[test]
    fn a_burst_declared_in_pieces_is_no_black_hole() {
        let now = Instant::now();
        let mut m = MtuSearch::new(1200, 1452);
        m.on_probe_sent(1452);
        m.on_probe_acked(1452);
        for _ in 0..10 {
            assert!(!m.on_lost(now, 1452));
        }
        assert_eq!(m.current(), 1452);
        // The small ones pass, the large ones do not: now it is one.
        m.on_acked(1200);
        assert!(!m.on_lost(now, 1452));
        assert!(!m.on_lost(now, 1452));
        m.on_acked(1200);
        assert!(m.on_lost(now, 1452));
        assert_eq!(m.current(), 1200);
    }

    #[test]
    fn a_search_that_ended_early_is_repeated_now_and_then() {
        let mut now = Instant::now();
        let mut m = MtuSearch::new(1200, 1452);
        for path in [1300, 1452] {
            while let Some(size) = m.next_probe(now) {
                m.on_probe_sent(size);
                if size <= path {
                    m.on_probe_acked(size);
                } else {
                    m.on_probe_lost(size);
                }
            }
            assert!(path - m.current() < DONE_WITHIN.into());
            now += RAISE;
        }
        // Nothing more to find.
        assert_eq!(m.next_probe(now + RAISE), None);
        assert_eq!(m.again, None);
    }
}
