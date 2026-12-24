//! A packet number space (RFC 9000, 12.3): Initial, Handshake or
//! application data. It numbers the packets sent, remembers them until
//! they are acknowledged or declared lost, tracks what was received, and
//! decides when an ACK is due (RFC 9000, 13.2).
//!
//! Time comes in as an argument (`now`), never from the clock, so the
//! simulation driver can run a space on virtual time.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::frame::{Ack, Ecn};
use super::pack::Pack;
use super::ranges::RangeSet;
use super::recovery::EcnCodepoint;

/// The three spaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SpaceId {
    Initial,
    Handshake,
    Data,
}

/// The most ACK ranges remembered per space: a peer that skips every
/// other packet number cannot grow the set past it (older ranges were
/// reported already, RFC 9000 13.2.3).
pub const MAX_ACK_RANGES: usize = 64;

/// One packet sent and not yet acknowledged or lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sent {
    pub pn: u64,
    pub time: Instant,
    /// Bytes on the wire, for congestion control.
    pub size: u16,
    pub ack_eliciting: bool,
    /// Counts toward bytes in flight (anything but an ACK-only or
    /// PADDING-only packet... and CONNECTION_CLOSE).
    pub in_flight: bool,
    /// Where the frames to resend live, in the connection's retransmit
    /// queue (opaque here).
    pub token: u32,
    /// Sent with the ECT(0) codepoint, for ECN validation.
    pub ecn: bool,
}

/// What an ACK frame did to a space.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Acked {
    /// The packets it acknowledged for the first time, lowest first.
    pub packets: Vec<Sent>,
    /// An RTT sample (RFC 9002, 5.1): set when the largest acknowledged
    /// packet is newly acknowledged and some newly acknowledged packet was
    /// ack-eliciting. The peer's ack delay is not subtracted.
    pub rtt_sample: Option<Duration>,
    /// Whether the largest acknowledged packet number went up.
    pub largest_increased: bool,
}

/// Why an ACK frame was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckError {
    /// It acknowledges a packet number never sent: PROTOCOL_VIOLATION
    /// (RFC 9000, 13.1).
    Unsent,
}

#[derive(Debug)]
pub struct Space {
    pub id: SpaceId,
    // Sending.
    next_pn: u64,
    largest_acked: Option<u64>,
    /// Ascending by packet number.
    sent: VecDeque<Sent>,
    // Receiving.
    received: RangeSet,
    /// Numbers below it count as received: their ranges were forgotten
    /// past [`MAX_ACK_RANGES`].
    floor: u64,
    largest_received_time: Option<Instant>,
    /// Ack-eliciting packets received since the last ACK sent.
    unacked_eliciting: u64,
    /// When an ACK must go out at the latest; `None` if none is owed.
    ack_deadline: Option<Instant>,
    /// Send an ACK in the next packet.
    ack_now: bool,
    /// ECN counts of received packets (RFC 9000, 13.4.1).
    pub ecn_received: Ecn,
    /// When the last ack-eliciting packet was sent, for the probe timeout.
    last_eliciting: Option<Instant>,
    /// Ack-eliciting packets in flight.
    eliciting_in_flight: usize,
    /// When the oldest packet not yet lost by time becomes lost (RFC 9002,
    /// 6.1.2), if one is waiting.
    pub loss_time: Option<Instant>,
}

/// How a received packet should be acknowledged in the application space
/// (RFC 9000 13.2.1, and draft-ietf-quic-ack-frequency once negotiated).
#[derive(Clone, Copy, Debug)]
pub struct AckPolicy {
    /// Our max_ack_delay.
    pub max_delay: Duration,
    /// ACK after this many ack-eliciting packets (RFC 9000: 2).
    pub eliciting_threshold: u64,
    /// ACK at once when a packet arrives out of order (RFC 9000: yes; the
    /// ACK frequency extension's reordering threshold 0 turns it off).
    pub on_reorder: bool,
}

impl Default for AckPolicy {
    fn default() -> AckPolicy {
        AckPolicy {
            max_delay: Duration::from_millis(25),
            eliciting_threshold: 2,
            on_reorder: true,
        }
    }
}

impl Space {
    pub const fn new(id: SpaceId) -> Space {
        Space {
            id,
            next_pn: 0,
            largest_acked: None,
            sent: VecDeque::new(),
            received: RangeSet::new(),
            floor: 0,
            largest_received_time: None,
            unacked_eliciting: 0,
            ack_deadline: None,
            ack_now: false,
            ecn_received: Ecn {
                ect0: 0,
                ect1: 0,
                ce: 0,
            },
            last_eliciting: None,
            eliciting_in_flight: 0,
            loss_time: None,
        }
    }

    /// Whether nothing sent waits for its acknowledgement and nothing
    /// received for ours.
    pub fn is_quiet(&self) -> bool {
        self.sent.is_empty()
            && self.unacked_eliciting == 0
            && self.ack_deadline.is_none()
            && !self.ack_now
            && self.loss_time.is_none()
    }

    /// The space of a connection at rest ([`Space::is_quiet`]).
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let Space {
            id: _,
            next_pn,
            largest_acked,
            sent: _,
            received,
            floor,
            largest_received_time,
            unacked_eliciting: _,
            ack_deadline: _,
            ack_now: _,
            ecn_received: Ecn { ect0, ect1, ce },
            last_eliciting,
            eliciting_in_flight: _,
            loss_time: _,
        } = self;
        p.u64s([next_pn, floor, ect0, ect1, ce]);
        p.option_u64(largest_acked);
        p.ranges(received);
        p.option_instant(largest_received_time);
        p.option_instant(last_eliciting);
    }

    /// The number the next packet gets.
    pub fn next_pn(&self) -> u64 {
        self.next_pn
    }

    pub fn largest_acked(&self) -> Option<u64> {
        self.largest_acked
    }

    /// The largest packet number received, for decoding truncated packet
    /// numbers (`packet::decode_pn`).
    pub fn largest_received(&self) -> Option<u64> {
        self.received.max()
    }

    /// Packets in flight, lowest first.
    pub fn sent(&self) -> impl Iterator<Item = &Sent> {
        self.sent.iter()
    }

    /// Records a packet just sent and returns its number.
    pub fn on_sent(
        &mut self,
        now: Instant,
        size: u16,
        ack_eliciting: bool,
        in_flight: bool,
        token: u32,
        ecn: bool,
    ) -> u64 {
        let pn = self.next_pn;
        self.next_pn += 1;
        if ack_eliciting {
            self.last_eliciting = Some(now);
            self.eliciting_in_flight += 1;
        }
        if ack_eliciting || in_flight {
            self.sent.push_back(Sent {
                pn,
                time: now,
                size,
                ack_eliciting,
                in_flight,
                token,
                ecn,
            });
        }
        pn
    }

    /// Whether `pn` was received already (a duplicate to drop before
    /// processing its frames, RFC 9000 12.3).
    pub fn is_duplicate(&self, pn: u64) -> bool {
        pn < self.floor || self.received.contains(pn)
    }

    /// Records a packet received and authenticated.
    pub fn on_received(&mut self, now: Instant, pn: u64, ack_eliciting: bool, policy: &AckPolicy) {
        let largest = self.received.max();
        // Out of order: below the largest, or past a gap above it.
        let reordered = match largest {
            Some(l) => pn < l || pn > l + 1,
            None => pn != 0,
        };
        self.received.insert_one(pn);
        if self.received.len() > MAX_ACK_RANGES {
            self.received.keep_highest(MAX_ACK_RANGES);
            self.floor = self.received.min().unwrap_or(0);
        }
        if largest < Some(pn) {
            self.largest_received_time = Some(now);
        }
        if !ack_eliciting {
            return;
        }
        self.unacked_eliciting += 1;
        // Initial and Handshake: at once (RFC 9000, 13.2.1).
        if self.id != SpaceId::Data
            || self.unacked_eliciting >= policy.eliciting_threshold
            || (reordered && policy.on_reorder)
        {
            self.ack_now = true;
        } else if self.ack_deadline.is_none() {
            self.ack_deadline = Some(now + policy.max_delay);
        }
    }

    /// Counts the ECN codepoint of a packet just recorded by
    /// [`Space::on_received`] (RFC 9000, 13.4.1). A CE mark on an
    /// ack-eliciting packet is acknowledged at once, so the sender reacts
    /// to the congestion within a round trip (RFC 9000, 13.2.1).
    pub fn on_ecn(&mut self, codepoint: EcnCodepoint, ack_eliciting: bool) {
        match codepoint {
            EcnCodepoint::Ect0 => self.ecn_received.ect0 += 1,
            EcnCodepoint::Ect1 => self.ecn_received.ect1 += 1,
            EcnCodepoint::Ce => {
                self.ecn_received.ce += 1;
                if ack_eliciting {
                    self.ack_now = true;
                }
            }
        }
    }

    /// The ECN counts to put in an ACK frame: none until a marked packet
    /// arrived.
    pub fn ecn_counts(&self) -> Option<Ecn> {
        (self.ecn_received != Ecn::default()).then_some(self.ecn_received)
    }

    /// The next packet of this space carries an ACK, if anything was
    /// received, even with nothing new since the last one.
    pub fn ack_again(&mut self) {
        if self.has_ack_to_send() {
            self.ack_now = true;
        }
    }

    /// Whether the next packet of this space should carry an ACK.
    pub fn ack_due(&self, now: Instant) -> bool {
        self.ack_now || self.ack_deadline.is_some_and(|d| now >= d)
    }

    /// When the delayed ACK falls due, for the connection's timer.
    pub fn ack_deadline(&self) -> Option<Instant> {
        if self.ack_now {
            return None;
        }
        self.ack_deadline
    }

    /// Whether anything received is unacknowledged (an ACK may ride along
    /// any packet sent anyway).
    pub fn has_ack_to_send(&self) -> bool {
        !self.received.is_empty()
    }

    /// Whether a packet sent now should carry an ACK: one is due, or an
    /// ack-eliciting packet came since the last ACK. Packets after that
    /// carry none until something new arrives (RFC 9000, 13.2.1).
    pub fn ack_wanted(&self, now: Instant) -> bool {
        self.has_ack_to_send() && (self.ack_due(now) || self.unacked_eliciting > 0)
    }

    /// The ranges to put in an ACK frame, largest first, and the ack delay
    /// to report (time since the largest was received, unscaled).
    pub fn ack_frame(
        &self,
        now: Instant,
    ) -> (
        impl Iterator<Item = std::ops::RangeInclusive<u64>> + '_,
        Duration,
    ) {
        let delay = self
            .largest_received_time
            .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        (self.received.ack_ranges(), delay)
    }

    /// Call after a packet carrying an ACK of this space was sent.
    pub fn on_ack_sent(&mut self) {
        self.unacked_eliciting = 0;
        self.ack_deadline = None;
        self.ack_now = false;
    }

    /// Processes an ACK frame received in this space.
    pub fn on_ack(&mut self, now: Instant, ack: &Ack<'_>) -> Result<Acked, AckError> {
        if ack.largest >= self.next_pn {
            return Err(AckError::Unsent);
        }
        let mut out = Acked::default();
        if self.largest_acked < Some(ack.largest) {
            self.largest_acked = Some(ack.largest);
            out.largest_increased = true;
        }
        // Ranges come largest first; the sent queue is ascending. Walk the
        // ranges in ascending order alongside the queue.
        let mut ranges: Vec<_> = ack.ranges().collect();
        ranges.reverse();
        // An ACK of nothing still tracked (acknowledged before, or declared
        // lost) costs its ranges and a search each, not a pass over every
        // packet in flight: a packet holds some 280 of the smallest ACK
        // frames, and a peer may repeat them for as long as it likes.
        if !ranges.iter().any(|r| self.tracks_one_of(r)) {
            return Ok(out);
        }
        let mut r = ranges.iter().peekable();
        let mut largest_newly = None;
        let mut any_eliciting = false;
        self.sent.retain(|s| {
            while r.peek().is_some_and(|x| *x.end() < s.pn) {
                r.next();
            }
            let hit = r.peek().is_some_and(|x| x.contains(&s.pn));
            if hit {
                any_eliciting |= s.ack_eliciting;
                if s.ack_eliciting {
                    self.eliciting_in_flight -= 1;
                }
                if s.pn == ack.largest {
                    largest_newly = Some(s.time);
                }
                out.packets.push(*s);
            }
            !hit
        });
        if let (Some(t), true) = (largest_newly, any_eliciting) {
            out.rtt_sample = Some(now.saturating_duration_since(t));
        }
        Ok(out)
    }

    /// Whether a packet sent and not yet acknowledged or lost has its
    /// number in `range`. The queue is in ascending order of number.
    fn tracks_one_of(&self, range: &std::ops::RangeInclusive<u64>) -> bool {
        let first = self.sent.partition_point(|s| s.pn < *range.start());
        self.sent.get(first).is_some_and(|s| s.pn <= *range.end())
    }

    /// Removes packets the loss detector declared lost and returns them.
    pub fn remove_lost(&mut self, mut lost: impl FnMut(&Sent) -> bool) -> Vec<Sent> {
        let mut gone = Vec::new();
        let mut eliciting = 0;
        self.sent.retain(|s| {
            let l = lost(s);
            if l {
                eliciting += usize::from(s.ack_eliciting);
                gone.push(*s);
            }
            !l
        });
        self.eliciting_in_flight -= eliciting;
        gone
    }

    /// Declares lost what was sent before the largest acknowledged packet
    /// and is either [`PACKET_THRESHOLD`] packets older than it or sent
    /// more than `loss_delay` ago (RFC 9002, 6.1), sets
    /// [`Space::loss_time`] for the oldest packet that is neither yet, and
    /// returns the lost packets, lowest first.
    ///
    /// [`PACKET_THRESHOLD`]: super::recovery::PACKET_THRESHOLD
    pub fn detect_lost(&mut self, now: Instant, loss_delay: Duration) -> Vec<Sent> {
        self.loss_time = None;
        let Some(largest) = self.largest_acked else {
            return Vec::new();
        };
        let lost_before = now.checked_sub(loss_delay);
        let mut loss_time = None;
        let lost = self.remove_lost(|s| {
            if s.pn > largest {
                return false;
            }
            if lost_before.is_some_and(|b| s.time <= b)
                || largest >= s.pn + super::recovery::PACKET_THRESHOLD
            {
                return true;
            }
            let t = s.time + loss_delay;
            loss_time = Some(loss_time.map_or(t, |l: Instant| l.min(t)));
            false
        });
        self.loss_time = loss_time;
        lost
    }

    /// When the last ack-eliciting packet was sent, while one is in flight.
    pub fn last_eliciting(&self) -> Option<Instant> {
        (self.eliciting_in_flight > 0)
            .then_some(self.last_eliciting)
            .flatten()
    }

    /// The oldest ack-eliciting packet in flight, for a probe to resend.
    pub fn oldest_eliciting(&self) -> Option<&Sent> {
        self.sent.iter().find(|s| s.ack_eliciting)
    }

    /// Drops everything sent and received: the space's keys were discarded
    /// (RFC 9001, 4.9). Returns the packets that were in flight so their
    /// bytes leave the congestion window.
    pub fn discard(&mut self) -> VecDeque<Sent> {
        self.received = RangeSet::new();
        self.on_ack_sent();
        self.eliciting_in_flight = 0;
        self.loss_time = None;
        std::mem::take(&mut self.sent)
    }
}

/// A connection's three spaces, by index (Initial, Handshake, Data). The
/// first two go when the handshake is confirmed.
#[derive(Debug)]
pub struct Spaces {
    early: Option<Box<[Space; 2]>>,
    data: Space,
}

impl Default for Spaces {
    fn default() -> Spaces {
        Spaces {
            early: Some(Self::early()),
            data: Space::new(SpaceId::Data),
        }
    }
}

impl Spaces {
    fn early() -> Box<[Space; 2]> {
        Box::new([Space::new(SpaceId::Initial), Space::new(SpaceId::Handshake)])
    }

    /// Frees the Initial and Handshake spaces, both discarded. Looked at
    /// again, they are empty.
    pub fn drop_early(&mut self) {
        self.early = None;
    }
}

impl std::ops::Index<usize> for Spaces {
    type Output = Space;

    fn index(&self, i: usize) -> &Space {
        static GONE: [Space; 2] = [Space::new(SpaceId::Initial), Space::new(SpaceId::Handshake)];
        match i {
            2 => &self.data,
            _ => &self.early.as_deref().unwrap_or(&GONE)[i],
        }
    }
}

impl std::ops::IndexMut<usize> for Spaces {
    fn index_mut(&mut self, i: usize) -> &mut Space {
        match i {
            2 => &mut self.data,
            _ => &mut self.early.get_or_insert_with(Self::early)[i],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::frame::{self, Frame};

    fn ack_of(ranges: &[std::ops::RangeInclusive<u64>], buf: &mut [u8]) -> usize {
        frame::write_ack(buf, ranges, 0, None).unwrap().0
    }

    fn parse_ack(buf: &[u8]) -> Ack<'_> {
        match frame::parse(buf).unwrap().0 {
            Frame::Ack(a) => a,
            f => panic!("{f:?}"),
        }
    }

    #[test]
    fn a_space_that_owes_or_waits_is_not_quiet() {
        let now = Instant::now();
        let waits: [fn(&mut Space, Instant); 5] = [
            |s, now| _ = s.on_sent(now, 1200, true, true, 0, false),
            |s, _| s.unacked_eliciting = 1,
            |s, now| s.ack_deadline = Some(now),
            |s, _| s.ack_now = true,
            |s, now| s.loss_time = Some(now),
        ];
        assert!(Space::new(SpaceId::Data).is_quiet());
        for (i, wait) in waits.into_iter().enumerate() {
            let mut s = Space::new(SpaceId::Data);
            wait(&mut s, now);
            assert!(!s.is_quiet(), "{i}");
        }
    }

    #[test]
    fn acks_remove_sent_packets_and_sample_rtt() {
        let t0 = Instant::now();
        let mut s = Space::new(SpaceId::Data);
        for i in 0..10 {
            let pn = s.on_sent(
                t0 + Duration::from_millis(i),
                1200,
                true,
                true,
                i as u32,
                false,
            );
            assert_eq!(pn, i);
        }
        // An ACK-only packet is numbered but not remembered.
        assert_eq!(s.on_sent(t0, 50, false, false, 0, false), 10);
        assert_eq!(s.sent().count(), 10);
        let mut buf = [0; 64];
        let n = ack_of(&[7..=9, 2..=4], &mut buf);
        let now = t0 + Duration::from_millis(30);
        let a = s.on_ack(now, &parse_ack(&buf[..n])).unwrap();
        let pns: Vec<_> = a.packets.iter().map(|p| p.pn).collect();
        assert_eq!(pns, [2, 3, 4, 7, 8, 9]);
        assert_eq!(a.rtt_sample, Some(Duration::from_millis(21)));
        assert!(a.largest_increased);
        assert_eq!(s.largest_acked(), Some(9));
        let left: Vec<_> = s.sent().map(|p| p.pn).collect();
        assert_eq!(left, [0, 1, 5, 6]);
        // The same ACK again acknowledges nothing new and samples nothing.
        let a = s.on_ack(now, &parse_ack(&buf[..n])).unwrap();
        assert_eq!(a, Acked::default());
        // An ACK of a packet never sent is a protocol violation.
        let n = ack_of(std::slice::from_ref(&(11..=11)), &mut buf);
        assert_eq!(s.on_ack(now, &parse_ack(&buf[..n])), Err(AckError::Unsent));
        // Lost packets leave; discarding the keys empties the space.
        let lost = s.remove_lost(|p| p.pn < 5);
        assert_eq!(lost.len(), 2);
        assert_eq!(s.discard().len(), 2);
        assert_eq!(s.sent().count(), 0);
    }

    /// An ACK whose ranges name nothing still tracked returns before
    /// the pass over the queue; one tracked packet among stale ranges is
    /// still found.
    #[test]
    fn acks_of_nothing_tracked() {
        let t0 = Instant::now();
        let mut s = Space::new(SpaceId::Data);
        for i in 0..10 {
            // Every third packet is an ACK alone: numbered, not tracked.
            s.on_sent(t0, 1200, i % 3 != 0, i % 3 != 0, i, false);
        }
        let tracked = |s: &Space| s.sent().map(|p| p.pn).collect::<Vec<_>>();
        assert_eq!(tracked(&s), [1, 2, 4, 5, 7, 8]);
        let mut buf = [0; 64];
        // Between tracked packets, below them and above them.
        let n = ack_of(&[9..=9, 6..=6, 3..=3, 0..=0], &mut buf);
        let a = s.on_ack(t0, &parse_ack(&buf[..n])).unwrap();
        assert!(a.packets.is_empty() && a.rtt_sample.is_none());
        assert!(a.largest_increased);
        assert_eq!(s.largest_acked(), Some(9));
        assert_eq!(tracked(&s), [1, 2, 4, 5, 7, 8]);
        // The last range alone has one.
        let n = ack_of(&[9..=9, 6..=6, 3..=4], &mut buf);
        let a = s.on_ack(t0, &parse_ack(&buf[..n])).unwrap();
        assert_eq!(a.packets.iter().map(|p| p.pn).collect::<Vec<_>>(), [4]);
        assert_eq!(tracked(&s), [1, 2, 5, 7, 8]);
        // A range that spans tracked and untracked packets.
        let n = ack_of(std::slice::from_ref(&(6..=9)), &mut buf);
        let a = s.on_ack(t0, &parse_ack(&buf[..n])).unwrap();
        assert_eq!(a.packets.iter().map(|p| p.pn).collect::<Vec<_>>(), [7, 8]);
        assert_eq!(tracked(&s), [1, 2, 5]);
        assert_eq!(s.eliciting_in_flight, 3);
    }

    #[test]
    fn acks_are_owed_as_rfc_9000_section_13_2_says() {
        let t0 = Instant::now();
        let p = AckPolicy::default();
        // Application data: every second ack-eliciting packet, or after
        // max_ack_delay.
        let mut s = Space::new(SpaceId::Data);
        s.on_received(t0, 0, true, &p);
        assert!(!s.ack_due(t0));
        assert_eq!(s.ack_deadline(), Some(t0 + p.max_delay));
        assert!(s.ack_due(t0 + p.max_delay));
        s.on_received(t0, 1, true, &p);
        assert!(s.ack_due(t0));
        s.on_ack_sent();
        assert!(!s.ack_due(t0 + Duration::from_secs(1)));
        // Non-eliciting packets never make an ACK due.
        s.on_received(t0, 2, false, &p);
        assert!(!s.ack_due(t0 + Duration::from_secs(1)));
        // A first packet above 0 does not make the lower numbers
        // duplicates: they may still arrive.
        let mut late = Space::new(SpaceId::Data);
        late.on_received(t0, 5, true, &p);
        assert!(!late.is_duplicate(0) && late.is_duplicate(5));
        // Out of order: at once.
        s.on_received(t0, 5, true, &p);
        assert!(s.ack_due(t0));
        s.on_ack_sent();
        s.on_received(t0, 4, true, &p);
        assert!(s.ack_due(t0));
        let (ranges, _) = s.ack_frame(t0);
        assert_eq!(ranges.collect::<Vec<_>>(), [4..=5, 0..=2]);
        // Handshake packets: at once.
        let mut h = Space::new(SpaceId::Handshake);
        h.on_received(t0, 0, true, &p);
        assert!(h.ack_due(t0));
        // The ACK frequency extension raises the threshold and can ignore
        // reordering.
        let lazy = AckPolicy {
            eliciting_threshold: 10,
            on_reorder: false,
            ..p
        };
        let mut s = Space::new(SpaceId::Data);
        for pn in [0, 2, 1, 3, 4, 5, 6, 7, 8] {
            s.on_received(t0, pn, true, &lazy);
            assert!(!s.ack_due(t0));
        }
        s.on_received(t0, 9, true, &lazy);
        assert!(s.ack_due(t0));
    }

    #[test]
    fn duplicates_and_old_ranges() {
        let t0 = Instant::now();
        let p = AckPolicy::default();
        let mut s = Space::new(SpaceId::Data);
        for pn in (0..400).step_by(2) {
            s.on_received(t0, pn, false, &p);
        }
        // Only the newest ranges are kept; older numbers count as seen.
        assert_eq!(s.ack_frame(t0).0.count(), MAX_ACK_RANGES);
        assert!(s.is_duplicate(0) && s.is_duplicate(1) && s.is_duplicate(398));
        assert!(!s.is_duplicate(397) && !s.is_duplicate(400));
        assert_eq!(s.largest_received(), Some(398));
        // The ack delay is the time since the largest arrived.
        s.on_received(t0 + Duration::from_millis(3), 401, true, &p);
        let (_, d) = s.ack_frame(t0 + Duration::from_millis(10));
        assert_eq!(d, Duration::from_millis(7));
    }
}
