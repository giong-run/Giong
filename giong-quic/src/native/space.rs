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
use super::ranges::{shed, RangeSet};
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

/// From this many ranges on, a receiver asks for an acknowledgement of its
/// ACKs, once every [`QUIET_ACKS`] of them that went without asking.
const ACK_RANGES_ASK: usize = 4;
const QUIET_ACKS: u32 = 16;
/// Not while more packets than this wait to be acknowledged: a peer that
/// never does would have any number of them remembered.
const ASKS_IN_FLIGHT: usize = 4;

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
    /// The network path it went out on ([`Space::path`]).
    pub path: u32,
    /// A packet sent after it and before the next one remembered was
    /// acknowledged: no outage reaches past it (RFC 9002, 7.6.2).
    pub heard_after: bool,
    /// Acknowledged or declared lost: only its place in the queue is left,
    /// until the packets before it are gone too.
    gone: bool,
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
    /// Which network path packets go out on now: a number of the
    /// connection's, kept with each packet.
    pub path: u32,
    /// The last number never used for a packet, and the next to be: an ACK
    /// of one is from a peer that acknowledges what it did not get, to
    /// have more sent than the path carries (RFC 9000, 21.4). Only in the
    /// application space, where there is something to gain. After
    /// [`Space::refused_early`], the last number before it.
    skipped: u64,
    skip_at: u64,
    largest_acked: Option<u64>,
    /// Ascending by packet number, the first never [`Sent::gone`]. A packet
    /// acknowledged or lost is marked and leaves with the front, so an ACK
    /// costs what it acknowledges and a search for each range, however
    /// much is in flight. Loss detection leaves few packets below the
    /// largest acknowledged, 192 at most on a path that reorders, so the
    /// marked ones never pile up.
    sent: VecDeque<Sent>,
    // Receiving.
    received: RangeSet,
    /// Numbers below it count as received: their ranges were forgotten
    /// past [`MAX_ACK_RANGES`].
    floor: u64,
    /// Packets handled and not acknowledged ([`Space::on_refused`]), which
    /// a copy is told from here. Hardly a connection has one.
    refused: Option<Box<RangeSet>>,
    largest_received_time: Option<Instant>,
    /// Ack-eliciting packets received since the last ACK sent.
    unacked_eliciting: u64,
    /// When an ACK must go out at the latest; `None` if none is owed.
    ack_deadline: Option<Instant>,
    /// Send an ACK in the next packet.
    ack_now: bool,
    /// For how many ack-eliciting packets more an ACK waits only
    /// [`ACK_AFTER_LOSS`].
    after_loss: u8,
    /// ACKs sent in a row in packets that ask for none themselves.
    quiet_acks: u32,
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

/// How long an ACK waits for a second packet after the peer lost one,
/// instead of max_ack_delay. A sender makes its window smaller for a loss,
/// and where that is a few packets, none may be on its way before the ACK is
/// there: the wait took a tenth off its rate. A TCP receiver acknowledges
/// each packet until the gap is filled (RFC 5681, 4.2); RFC 9000 (13.2.2)
/// leaves how often to the receiver.
const ACK_AFTER_LOSS: Duration = super::recovery::GRANULARITY;
/// For this many packets after the loss.
const AFTER_LOSS: u8 = 16;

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
            path: 0,
            skipped: u64::MAX,
            skip_at: u64::MAX,
            largest_acked: None,
            sent: VecDeque::new(),
            received: RangeSet::new(),
            floor: 0,
            refused: None,
            largest_received_time: None,
            unacked_eliciting: 0,
            ack_deadline: None,
            ack_now: false,
            after_loss: 0,
            quiet_acks: 0,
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

    /// From here on leaves out a packet number now and then (`skipped`): the
    /// next one up to as many packets on as were sent, and at least up to
    /// 64, so that a long transfer has a few of them in all and a peer
    /// cannot tell which.
    pub fn skip_numbers(&mut self) {
        use std::hash::BuildHasher;
        // Keyed by the system's random source, once per thread.
        #[cfg(not(test))]
        let random = std::hash::RandomState::new().hash_one(self.next_pn);
        // Tests: the same numbers for the same seed.
        #[cfg(test)]
        let random = std::hash::BuildHasherDefault::<std::hash::DefaultHasher>::default()
            .hash_one(super::random::<8>());
        self.skip_at = self.next_pn + 1 + random % self.next_pn.clamp(64, 1 << 20);
    }

    /// Leaves out the next packet number.
    pub fn skip_number(&mut self) {
        self.skipped = self.next_pn;
        self.next_pn += 1;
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

    /// The room for the packets sent, all of which are gone
    /// ([`Space::is_quiet`]), for another connection's.
    pub fn sent_room(&mut self) -> &mut VecDeque<Sent> {
        debug_assert!(self.sent.is_empty());
        &mut self.sent
    }

    /// The space of a connection at rest ([`Space::is_quiet`]).
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let Space {
            id: _,
            next_pn,
            path,
            skipped,
            skip_at,
            largest_acked,
            sent: _,
            received,
            floor,
            refused,
            largest_received_time,
            unacked_eliciting: _,
            ack_deadline: _,
            ack_now: _,
            after_loss,
            quiet_acks,
            ecn_received: Ecn { ect0, ect1, ce },
            last_eliciting,
            eliciting_in_flight: _,
            loss_time: _,
        } = self;
        p.u64s([next_pn, floor, ect0, ect1, ce]);
        p.option_u64(largest_acked);
        p.ranges(received);
        let mut some = refused.is_some();
        p.flags([&mut some]);
        if some {
            p.ranges(refused.get_or_insert_default());
        }
        p.option_instant(largest_received_time);
        p.option_instant(last_eliciting);
        p.u32(path);
        p.u32(quiet_acks);
        p.u8(after_loss);
        // The largest number stands for none: one byte that way.
        for pn in [skipped, skip_at] {
            let mut after = pn.wrapping_add(1);
            p.u64(&mut after);
            *pn = after.wrapping_sub(1);
        }
    }

    /// The most bytes [`Space::pack`] writes for the packet numbers received.
    pub fn received_packed(&self) -> usize {
        let refused = self.refused.as_ref().map_or(0, |r| r.len());
        (self.received.len() + refused) * 2 * Pack::NUMBER
    }

    /// Leaves out none from here on.
    #[cfg(test)]
    pub fn skip_none(&mut self) {
        self.skip_at = u64::MAX;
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
        self.sent.iter().filter(|s| !s.gone)
    }

    /// Lets go of the packets at the front that are acknowledged or lost.
    fn trim_sent(&mut self) {
        while self.sent.front().is_some_and(|s| s.gone) {
            self.sent.pop_front();
        }
    }

    /// Gives back the room of a burst that is over.
    pub fn shed(&mut self) {
        shed!(self.sent);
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
        if self.next_pn >= self.skip_at {
            self.skip_number();
            self.skip_numbers();
        }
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
                path: self.path,
                heard_after: false,
                gone: false,
            });
        }
        pn
    }

    /// Whether `pn` was received already (a duplicate to drop before
    /// processing its frames, RFC 9000 12.3).
    pub fn is_duplicate(&self, pn: u64) -> bool {
        pn < self.floor
            || self.received.contains(pn)
            || self.refused.as_ref().is_some_and(|r| r.contains(pn))
    }

    /// Records a packet whose frames were handled but for data that could
    /// not be kept: it is not acknowledged, so that the peer sends the data
    /// again, and a copy of it is a duplicate all the same (RFC 9000, 12.3).
    pub fn on_refused(&mut self, pn: u64) {
        let refused = self.refused.get_or_insert_default();
        refused.remove_below(self.floor);
        refused.insert_one(pn);
        if refused.len() > MAX_ACK_RANGES {
            // Below what is remembered, nothing is certain to be new.
            refused.keep_highest(MAX_ACK_RANGES);
            self.floor = refused.min().unwrap_or(0);
        }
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
            self.floor = self.floor.max(self.received.min().unwrap_or(0));
        }
        if largest < Some(pn) {
            self.largest_received_time = Some(now);
        }
        if !ack_eliciting {
            return;
        }
        self.unacked_eliciting += 1;
        let mut wait = policy.max_delay;
        if self.after_loss > 0 {
            self.after_loss -= 1;
            wait = wait.min(ACK_AFTER_LOSS);
        }
        // Initial and Handshake: at once (RFC 9000, 13.2.1).
        if self.id != SpaceId::Data
            || self.unacked_eliciting >= policy.eliciting_threshold
            || (reordered && policy.on_reorder)
        {
            self.ack_now = true;
        } else if self.ack_deadline.is_none() {
            self.ack_deadline = Some(now + wait);
        }
    }

    /// Stream data came past a hole: the peer lost what goes there, and the
    /// ACKs of the packets that follow wait less. A packet number left out
    /// says nothing of the kind, because a sender skips some on purpose
    /// (RFC 9000, 21.4). Not if the peer asked for no ACK sooner for what
    /// comes out of order.
    pub fn on_hole(&mut self, policy: &AckPolicy) {
        if policy.on_reorder {
            self.after_loss = AFTER_LOSS;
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

    /// The peer has an ACK frame of ours that reported everything up to
    /// `largest`: the ranges below the one that holds it need no more
    /// reporting (RFC 9000, 13.2.4), and what is still missing there counts
    /// as received, since the sender took it for lost.
    pub fn on_ack_acked(&mut self, largest: u64) {
        if let Some(r) = self.received.range_of(largest) {
            self.floor = self.floor.max(r.start);
            self.received.remove_below(r.start);
        }
    }

    /// Whether the next packet, though it has nothing but an ACK to say,
    /// should ask for one: ranges pile up that a peer who never
    /// acknowledges our ACKs keeps us reporting, in each of them (RFC 9000,
    /// 13.2.4).
    pub fn wants_ack_of_ack(&self) -> bool {
        self.eliciting_in_flight <= ASKS_IN_FLIGHT
            && self.received.len() >= ACK_RANGES_ASK
            && self.quiet_acks >= QUIET_ACKS
    }

    /// Call after a packet carrying an ACK of this space was sent, with
    /// whether it is ack-eliciting itself.
    pub fn on_ack_sent(&mut self, eliciting: bool) {
        self.quiet_acks = if eliciting {
            0
        } else {
            self.quiet_acks.saturating_add(1)
        };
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
        // Each range is searched for, then walked: an ACK costs what it
        // acknowledges, not a pass over every packet in flight, and one of
        // nothing still tracked costs its ranges alone. A packet holds some
        // 280 of the smallest ACK frames, and a peer may repeat them for as
        // long as it likes.
        let mut largest_newly = None;
        let mut any_eliciting = false;
        for range in ack.ranges() {
            if range.contains(&self.skipped) {
                return Err(AckError::Unsent);
            }
            // The packets of `range`, highest first as the ranges are.
            let end = self.sent.partition_point(|s| s.pn <= *range.end());
            for s in self.sent.range_mut(..end).rev() {
                if s.pn < *range.start() {
                    s.heard_after = true;
                    break;
                }
                if s.gone {
                    continue;
                }
                any_eliciting |= s.ack_eliciting;
                self.eliciting_in_flight -= usize::from(s.ack_eliciting);
                if s.pn == ack.largest {
                    largest_newly = Some(s.time);
                }
                out.packets.push(*s);
                s.gone = true;
            }
        }
        out.packets.reverse();
        self.trim_sent();
        if let (Some(t), true) = (largest_newly, any_eliciting) {
            out.rtt_sample = Some(now.saturating_duration_since(t));
        }
        Ok(out)
    }

    /// Declares lost what was sent before the largest acknowledged packet
    /// and is either `threshold` packets older than it or sent more than
    /// `loss_delay` ago (RFC 9002, 6.1), sets [`Space::loss_time`] for the
    /// oldest packet that is neither yet, and returns the lost packets,
    /// lowest first.
    pub fn detect_lost(&mut self, now: Instant, loss_delay: Duration, threshold: u64) -> Vec<Sent> {
        self.loss_time = None;
        let mut lost = Vec::new();
        let Some(largest) = self.largest_acked else {
            return lost;
        };
        let lost_before = now.checked_sub(loss_delay);
        for s in &mut self.sent {
            if s.pn > largest {
                break;
            }
            if s.gone {
                continue;
            }
            if lost_before.is_some_and(|b| s.time <= b) || largest >= s.pn + threshold {
                self.eliciting_in_flight -= usize::from(s.ack_eliciting);
                lost.push(*s);
                s.gone = true;
                continue;
            }
            let t = s.time + loss_delay;
            self.loss_time = Some(self.loss_time.map_or(t, |l| l.min(t)));
        }
        self.trim_sent();
        lost
    }

    /// Takes out the packets `lost` picks, for tests.
    #[cfg(test)]
    pub fn remove_lost(&mut self, mut lost: impl FnMut(&Sent) -> bool) -> Vec<Sent> {
        let mut out = Vec::new();
        for s in self.sent.iter_mut().filter(|s| !s.gone) {
            if lost(s) {
                self.eliciting_in_flight -= usize::from(s.ack_eliciting);
                out.push(*s);
                s.gone = true;
            }
        }
        self.trim_sent();
        out
    }

    /// When the last ack-eliciting packet was sent, while one is in flight.
    pub fn last_eliciting(&self) -> Option<Instant> {
        (self.eliciting_in_flight > 0)
            .then_some(self.last_eliciting)
            .flatten()
    }

    /// When the last ack-eliciting packet was sent, whatever became of it.
    pub fn last_asked(&self) -> Option<Instant> {
        self.last_eliciting
    }

    /// The oldest ack-eliciting packet in flight, for a probe to resend.
    pub fn oldest_eliciting(&self) -> Option<&Sent> {
        self.sent().find(|s| s.ack_eliciting)
    }

    /// Drops everything sent and received: the space's keys were discarded
    /// (RFC 9001, 4.9). Returns the packets that were in flight so their
    /// bytes leave the congestion window.
    pub fn discard(&mut self) -> VecDeque<Sent> {
        self.received = RangeSet::new();
        self.refused = None;
        self.on_ack_sent(true);
        self.eliciting_in_flight = 0;
        self.loss_time = None;
        let mut sent = std::mem::take(&mut self.sent);
        sent.retain(|s| !s.gone);
        sent
    }

    /// [`Space::discard`] for early data the server refused. It has no keys
    /// to read those packets with, so an ACK of one is as wrong as that of a
    /// number left out (RFC 9001, 4.6.2). The last stands for all of them,
    /// for 64 packets at least before a number is left out in its place.
    pub fn refused_early(&mut self) -> VecDeque<Sent> {
        self.skipped = self.next_pn.checked_sub(1).unwrap_or(u64::MAX);
        self.skip_at = self.skip_at.saturating_add(64);
        self.discard()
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

    /// Those of a connection whose handshake is confirmed.
    pub const fn late() -> Spaces {
        Spaces {
            early: None,
            data: Space::new(SpaceId::Data),
        }
    }

    /// Frees the Initial and Handshake spaces, both discarded. Looked at
    /// again, they are empty.
    pub fn drop_early(&mut self) {
        self.early = None;
    }

    #[cfg(test)]
    pub fn has_early(&self) -> bool {
        self.early.is_some()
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

    /// RFC 9002, 6.1: lost three packets behind the largest acknowledged, or
    /// after a while; until then the oldest says when to look again.
    #[test]
    fn a_packet_is_lost_three_behind_or_in_time() {
        let (t0, ms) = (Instant::now(), Duration::from_millis);
        let mut s = Space::new(SpaceId::Data);
        for i in 0..5 {
            s.on_sent(t0 + ms(i), 1200, true, true, i as u32, false);
        }
        let mut buf = [0; 64];
        let n = ack_of(std::slice::from_ref(&(3..=3)), &mut buf);
        s.on_ack(t0 + ms(20), &parse_ack(&buf[..n])).unwrap();
        let lost = |s: &mut Space, at| {
            let lost = s.detect_lost(t0 + ms(at), ms(30), 3);
            lost.iter().map(|p| p.pn).collect::<Vec<_>>()
        };
        assert_eq!(lost(&mut s, 20), [0]);
        assert_eq!(s.loss_time, Some(t0 + ms(31)));
        assert_eq!(lost(&mut s, 30), []);
        assert_eq!(lost(&mut s, 31), [1]);
        assert_eq!(s.loss_time, Some(t0 + ms(32)));
        assert_eq!(lost(&mut s, 32), [2]);
        // Not what went after the largest, and nothing of the rest is kept.
        assert_eq!((lost(&mut s, 99), s.loss_time), (vec![], None));
        assert_eq!(s.sent.len(), 1);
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

    /// A sender that just lost packets has a small window: an ACK that waits
    /// max_ack_delay for a second packet holds it up.
    #[test]
    fn after_a_loss_an_ack_does_not_wait_long_for_a_second_packet() {
        let t0 = Instant::now();
        let p = AckPolicy::default();
        let mut s = Space::new(SpaceId::Data);
        // How long the ACK of a packet waits, one packet at a time.
        let wait = |s: &mut Space, pn, policy: &AckPolicy| {
            s.on_received(t0, pn, true, policy);
            let wait = match s.ack_due(t0) {
                true => Duration::ZERO,
                false => s.ack_deadline().expect("one is owed") - t0,
            };
            s.on_ack_sent(false);
            wait
        };
        assert_eq!(wait(&mut s, 0, &p), p.max_delay);
        // A number the peer left out on purpose: no data is missing.
        assert_eq!(wait(&mut s, 2, &p), Duration::ZERO);
        assert_eq!(wait(&mut s, 3, &p), p.max_delay);
        s.on_hole(&p);
        assert_eq!(wait(&mut s, 5, &p), Duration::ZERO, "the gap itself");
        for pn in 1..u64::from(AFTER_LOSS) {
            assert_eq!(wait(&mut s, 5 + pn, &p), ACK_AFTER_LOSS);
        }
        assert_eq!(wait(&mut s, 5 + u64::from(AFTER_LOSS), &p), p.max_delay);
        // Two packets need no waiting, as ever.
        s.on_hole(&p);
        s.on_received(t0, 70, true, &p);
        s.on_received(t0, 71, true, &p);
        assert!(s.ack_due(t0));
        // The peer asked for fewer ACKs.
        let mut s = Space::new(SpaceId::Data);
        let lazy = AckPolicy {
            on_reorder: false,
            ..p
        };
        for pn in [0, 3] {
            s.on_hole(&lazy);
            assert_eq!(wait(&mut s, pn, &lazy), p.max_delay);
        }
    }

    /// A peer may send PINGs and nothing else: every ACK of them asks for
    /// none itself, as no data and no credit goes out in between.
    #[test]
    fn a_receiver_that_only_acknowledges_may_go_on_forever() {
        let mut s = Space::new(SpaceId::Data);
        s.quiet_acks = u32::MAX;
        s.on_ack_sent(false);
        assert!(s.quiet_acks >= QUIET_ACKS);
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
        s.on_ack_sent(false);
        assert!(!s.ack_due(t0 + Duration::from_secs(1)));
        // Non-eliciting packets never make an ACK due.
        s.on_received(t0, 2, false, &p);
        assert!(!s.ack_due(t0 + Duration::from_secs(1)));
        // Not even with a CE mark (13.2.1): two ends would answer each
        // other's ACKs without end.
        s.on_ecn(EcnCodepoint::Ce, false);
        assert!(!s.ack_due(t0 + Duration::from_secs(1)));
        // A first packet above 0 does not make the lower numbers
        // duplicates: they may still arrive.
        let mut late = Space::new(SpaceId::Data);
        late.on_received(t0, 5, true, &p);
        assert!(!late.is_duplicate(0) && late.is_duplicate(5));
        // Out of order: at once.
        s.on_received(t0, 5, true, &p);
        assert!(s.ack_due(t0));
        s.on_ack_sent(false);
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

    /// An ACK the peer acknowledged takes the ranges below its largest
    /// along (RFC 9000, 13.2.4); the one that holds it stays, for decoding
    /// packet numbers.
    #[test]
    fn acknowledged_ranges_are_reported_no_more() {
        let t0 = Instant::now();
        let p = AckPolicy::default();
        let mut s = Space::new(SpaceId::Data);
        for pn in (0..40).filter(|pn| pn % 4 != 3) {
            s.on_received(t0, pn, true, &p);
        }
        assert_eq!(s.ack_frame(t0).0.count(), 10);
        s.on_ack_acked(37);
        let mut ranges = s.ack_frame(t0).0;
        assert_eq!((ranges.next(), ranges.next()), (Some(36..=38), None));
        drop(ranges);
        assert_eq!(s.largest_received(), Some(38));
        // What was missing below is not taken any more: the sender took it
        // for lost long ago.
        assert!(s.is_duplicate(35) && s.is_duplicate(38) && !s.is_duplicate(39));
        // An older one changes nothing.
        s.on_ack_acked(10);
        assert_eq!(s.ack_frame(t0).0.count(), 1);
    }

    /// Numbers are left out where a peer cannot guess, a few in a long
    /// transfer; an ACK that covers one is refused, one around it is not.
    #[test]
    fn an_ack_of_a_number_left_out_is_refused() {
        let t0 = Instant::now();
        let mut buf = [0; 64];
        let mut firsts = std::collections::HashSet::new();
        for _ in 0..50 {
            let mut s = Space::new(SpaceId::Data);
            s.skip_numbers();
            let mut last = 0;
            let mut skipped = Vec::new();
            for i in 0.. {
                let pn = s.on_sent(t0, 1200, true, true, i, false);
                if pn > last + 1 {
                    skipped.push(pn - 1);
                }
                last = pn;
                // Not where the number after the last packet is left out:
                // the space refuses that one then, and `skipped` lacks it.
                if i >= 99_999 && s.next_pn == last + 1 {
                    break;
                }
            }
            assert!(skipped[0] <= 65 && skipped.len() < 60, "{skipped:?}");
            firsts.insert(skipped[0]);
            let gap = *skipped.last().unwrap();
            let around = ack_of(&[gap + 1..=last, gap - 10..=gap - 1], &mut buf);
            assert!(s.on_ack(t0, &parse_ack(&buf[..around])).is_ok());
            let all = gap - 10..=last;
            let over = ack_of(std::slice::from_ref(&all), &mut buf);
            assert_eq!(
                s.on_ack(t0, &parse_ack(&buf[..over])),
                Err(AckError::Unsent)
            );
        }
        assert!(firsts.len() > 10, "the same numbers every time: {firsts:?}");
    }

    #[test]
    fn a_refused_packet_is_a_duplicate_and_goes_unacknowledged() {
        let t0 = Instant::now();
        let mut s = Space::new(SpaceId::Data);
        // Every third is left out, in order as they come.
        for pn in 0..600 {
            assert!(!s.is_duplicate(pn));
            match pn % 3 {
                0 => s.on_received(t0, pn, true, &AckPolicy::default()),
                1 => s.on_refused(pn),
                _ => continue,
            }
            assert!(s.is_duplicate(pn));
        }
        assert!((0..600).all(|pn| s.is_duplicate(pn) || pn % 3 == 2));
        assert!(s.ack_frame(t0).0.flatten().all(|pn| pn % 3 == 0));
        // What is remembered of them has a limit, and only what lies below
        // it is lost with them.
        let refused = s.refused.as_ref().unwrap();
        assert_eq!(refused.len(), MAX_ACK_RANGES);
        let lowest = 598 - 3 * (MAX_ACK_RANGES as u64 - 1);
        assert!((lowest..600).all(|pn| s.is_duplicate(pn) == (pn % 3 != 2)));
        assert!((0..lowest).all(|pn| s.is_duplicate(pn)));
    }

    /// The same where nothing else comes that would move the floor.
    #[test]
    fn packets_refused_one_after_another_take_a_bounded_place() {
        let mut s = Space::new(SpaceId::Data);
        for pn in (0..600).step_by(2) {
            assert!(!s.is_duplicate(pn));
            s.on_refused(pn);
        }
        assert_eq!(s.refused.as_ref().unwrap().len(), MAX_ACK_RANGES);
        assert!((0..600).step_by(2).all(|pn| s.is_duplicate(pn)));
        assert!(!s.is_duplicate(599));
    }

    #[test]
    fn an_ack_of_refused_early_data_is_refused() {
        let t0 = Instant::now();
        let mut buf = [0; 64];
        for _ in 0..50 {
            let mut s = Space::new(SpaceId::Data);
            for i in 0..3 {
                s.on_sent(t0, 1200, true, true, i, false);
            }
            s.skip_numbers();
            assert_eq!(s.refused_early().len(), 3);
            for i in 0..64 {
                assert_eq!(s.on_sent(t0, 1200, true, true, i, false), 3 + u64::from(i));
            }
            let n = ack_of(std::slice::from_ref(&(3..=66)), &mut buf);
            assert!(s.on_ack(t0, &parse_ack(&buf[..n])).is_ok());
            let n = ack_of(std::slice::from_ref(&(2..=66)), &mut buf);
            assert_eq!(s.on_ack(t0, &parse_ack(&buf[..n])), Err(AckError::Unsent));
        }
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
        // And not since a late one below it did.
        s.on_received(t0 + Duration::from_millis(9), 399, true, &p);
        let (_, d) = s.ack_frame(t0 + Duration::from_millis(10));
        assert_eq!(d, Duration::from_millis(7));
    }
}
