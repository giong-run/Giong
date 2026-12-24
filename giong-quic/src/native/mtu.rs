//! Path MTU discovery (RFC 9000 14.3, DPLPMTUD of RFC 8899): datagrams
//! start at 1,200 bytes, which every QUIC path carries, and padded PING
//! probes search upward for the largest size the path carries, up to the
//! limit set locally and the peer's max_udp_payload_size. A probe that is
//! acknowledged raises the size; one lost three times lowers the search's
//! ceiling. Lost probes are not a sign of congestion (RFC 9000, 14.4).

use super::pack::Pack;

/// The search stops when the bounds are this close: a few bytes more per
/// datagram are not worth more probes.
const DONE_WITHIN: usize = 20;
/// A size is given up after this many probes of it were lost.
const MAX_FAILS: u8 = 3;

#[derive(Clone, Debug)]
pub struct MtuSearch {
    /// The largest size confirmed: what datagrams are built to.
    current: usize,
    /// The smallest size not yet known to fail.
    high: usize,
    /// The probe in flight, by size.
    in_flight: Option<usize>,
    /// Probes of the next candidate lost in a row.
    fails: u8,
    /// Whether a probe has been sent yet (the first one tries `high`).
    started: bool,
}

impl MtuSearch {
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let MtuSearch {
            current,
            high,
            in_flight,
            fails,
            started,
        } = self;
        p.usize(current);
        p.usize(high);
        p.option(in_flight, 0, Pack::usize);
        let mut n = u32::from(*fails);
        p.u32(&mut n);
        *fails = n as u8;
        p.flags([started]);
    }

    /// `base` is the size every datagram may have (1,200 for QUIC v1),
    /// `max` the largest the local side will try.
    pub fn new(base: usize, max: usize) -> MtuSearch {
        MtuSearch {
            current: base,
            high: max.max(base),
            in_flight: None,
            fails: 0,
            started: false,
        }
    }

    pub fn current(&self) -> usize {
        self.current
    }

    /// The peer's max_udp_payload_size caps the search.
    pub fn set_peer_max(&mut self, max: u64) {
        let max = usize::try_from(max).unwrap_or(usize::MAX);
        self.high = self.high.min(max).max(self.current);
    }

    pub fn is_done(&self) -> bool {
        self.high - self.current < DONE_WITHIN
    }

    /// The size of the next probe, if one is due: none while one is in
    /// flight or once the search is done. The first probe tries the
    /// ceiling (most paths carry it); the rest bisect.
    pub fn next_probe(&self) -> Option<usize> {
        if self.in_flight.is_some() || self.is_done() {
            return None;
        }
        Some(if self.started {
            self.current + (self.high - self.current).div_ceil(2)
        } else {
            self.high
        })
    }

    pub fn on_probe_sent(&mut self, size: usize) {
        self.in_flight = Some(size);
        self.started = true;
    }

    pub fn on_probe_acked(&mut self, size: usize) {
        if self.in_flight == Some(size) {
            self.in_flight = None;
        }
        self.fails = 0;
        self.current = self.current.max(size).min(self.high);
    }

    pub fn on_probe_lost(&mut self, size: usize) {
        if self.in_flight != Some(size) {
            return;
        }
        self.in_flight = None;
        self.fails += 1;
        if self.fails >= MAX_FAILS {
            self.fails = 0;
            self.high = (size - 1).max(self.current);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the search against a path that carries `path` bytes.
    fn search(max: usize, path: usize) -> (usize, usize) {
        let mut m = MtuSearch::new(1200, max);
        let mut probes = 0;
        while let Some(size) = m.next_probe() {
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
                found <= path && path - found < DONE_WITHIN,
                "{path}: {found}"
            );
            // Three losses per ceiling given up, a handful of halvings.
            assert!(probes < 30, "{path}: {probes} probes");
        }
    }

    #[test]
    fn the_peer_caps_the_search_and_late_answers_change_nothing() {
        let mut m = MtuSearch::new(1200, 9000);
        m.set_peer_max(1350);
        assert_eq!(m.next_probe(), Some(1350));
        m.on_probe_sent(1350);
        assert_eq!(m.next_probe(), None, "one probe at a time");
        // A loss of something else is not this probe's.
        m.on_probe_lost(1300);
        assert_eq!(m.next_probe(), None);
        m.on_probe_acked(1350);
        assert_eq!(m.current(), 1350);
        assert!(m.is_done());
        // A peer limit below the base changes nothing.
        let mut m = MtuSearch::new(1200, 1452);
        m.set_peer_max(1000);
        assert_eq!(m.current(), 1200);
        assert!(m.is_done());
    }
}
