//! Streams (RFC 9000, sections 2-4): IDs, the send and receive halves with
//! their flow control, connection-level flow control, and stream limits.
//!
//! Send data is held as the `Bytes` the application handed over (a
//! `write_chunk` costs no copy until the frame is written into the packet)
//! and kept until acknowledged, so lost ranges can go again.

use std::collections::VecDeque;
use std::ops::Range;

use bytes::Bytes;

use super::assemble::{Assembler, Refused};
use super::frame::{code, MAX_STREAMS};
use super::pack::Pack;
use super::ranges::RangeSet;
use super::varint;

/// Who opened a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Initiator {
    Client,
    Server,
}

/// A stream's direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Bi,
    Uni,
}

/// A stream ID (RFC 9000, 2.1): bit 0 says who opened it, bit 1 whether it
/// is unidirectional.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StreamId(pub u64);

impl StreamId {
    pub fn new(initiator: Initiator, dir: Dir, index: u64) -> StreamId {
        StreamId(
            index << 2
                | u64::from(initiator == Initiator::Server)
                | u64::from(dir == Dir::Uni) << 1,
        )
    }
    pub fn initiator(self) -> Initiator {
        if self.0 & 1 == 0 {
            Initiator::Client
        } else {
            Initiator::Server
        }
    }
    pub fn dir(self) -> Dir {
        if self.0 & 2 == 0 {
            Dir::Bi
        } else {
            Dir::Uni
        }
    }
    /// The stream's number among those of its initiator and direction.
    pub fn index(self) -> u64 {
        self.0 >> 2
    }
}

/// A stream-level error, as the connection closes with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error {
    pub code: u64,
    pub reason: &'static str,
}

fn err(code: u64, reason: &'static str) -> Error {
    Error { code, reason }
}

/// Bytes queued on a send stream, from the first unacknowledged offset.
#[derive(Debug, Default)]
pub struct SendBuf {
    /// Chunks in order; the first starts at `base`.
    chunks: VecDeque<Bytes>,
    base: u64,
    /// Offset after the last byte queued.
    end: u64,
    /// The first byte never sent.
    next: u64,
    acked: RangeSet,
    lost: RangeSet,
}

impl SendBuf {
    /// The buffer of a connection at rest, everything in it acknowledged.
    fn pack(&mut self, p: &mut Pack<'_>) {
        let SendBuf {
            chunks: _,
            base,
            end,
            next,
            acked: _,
            lost: _,
        } = self;
        p.u64(base);
        (*end, *next) = (*base, *base);
    }

    pub fn push(&mut self, data: Bytes) {
        if !data.is_empty() {
            self.end += data.len() as u64;
            self.chunks.push_back(data);
        }
    }

    pub fn end(&self) -> u64 {
        self.end
    }

    /// The first offset never sent.
    pub fn next_offset(&self) -> u64 {
        self.next
    }

    /// Bytes queued and not yet acknowledged.
    pub fn unacked(&self) -> u64 {
        self.end - self.base
    }

    pub fn has_lost(&self) -> bool {
        !self.lost.is_empty()
    }

    pub fn has_new(&self) -> bool {
        self.next < self.end
    }

    /// The next range to send, of at most `max` bytes: lost bytes first;
    /// new ones only below `limit` (flow control). Marks it sent.
    pub fn next_range(&mut self, max: u64, limit: u64) -> Option<Range<u64>> {
        if max == 0 {
            return None;
        }
        let first_lost = self.lost.iter().next();
        if let Some(r) = first_lost {
            let r = r.start..r.end.min(r.start + max);
            self.lost.remove_below(r.end);
            return Some(r);
        }
        let stop = self.end.min(limit).min(self.next + max);
        if stop <= self.next {
            return None;
        }
        let r = self.next..stop;
        self.next = stop;
        Some(r)
    }

    /// The bytes of `range` (inside what is queued and unacknowledged), as
    /// the slices of the chunks that hold them.
    pub fn slices(&self, range: Range<u64>) -> impl Iterator<Item = &[u8]> {
        let mut at = self.base;
        self.chunks.iter().filter_map(move |c| {
            let (s, e) = (at, at + c.len() as u64);
            at = e;
            let (lo, hi) = (range.start.max(s), range.end.min(e));
            (lo < hi).then(|| &c[(lo - s) as usize..(hi - s) as usize])
        })
    }

    pub fn on_acked(&mut self, range: Range<u64>) {
        self.acked.insert(range);
        let done = self.acked.contiguous_from(self.base);
        while let Some(c) = self.chunks.front_mut() {
            let len = c.len() as u64;
            if self.base + len <= done {
                self.base += len;
                self.chunks.pop_front();
            } else {
                if done > self.base {
                    let _ = c.split_to((done - self.base) as usize);
                    self.base = done;
                }
                break;
            }
        }
        self.base = self.base.max(done.min(self.end));
        self.acked.remove_below(self.base);
        self.lost.remove_below(self.base);
    }

    /// A frame carrying `range` was lost: what is not acknowledged since
    /// goes again.
    pub fn on_lost(&mut self, range: Range<u64>) {
        let mut at = range.start.max(self.base);
        for a in self.acked.iter() {
            if a.start >= range.end {
                break;
            }
            if a.end <= at {
                continue;
            }
            if a.start > at {
                self.lost.insert(at..a.start);
            }
            at = at.max(a.end);
        }
        if at < range.end {
            self.lost.insert(at..range.end);
        }
    }

    /// Whether every byte queued was acknowledged.
    pub fn all_acked(&self) -> bool {
        self.base == self.end
    }
}

/// The sending half of a stream.
#[derive(Debug, Default)]
pub struct Send {
    pub buf: SendBuf,
    /// The peer's limit on this stream (MAX_STREAM_DATA).
    pub max_data: u64,
    /// The application finished the stream.
    pub fin: bool,
    /// The FIN was sent (in a frame not known lost).
    pub fin_sent: bool,
    pub fin_acked: bool,
    /// RESET_STREAM to send or sent, with its error code.
    pub reset: Option<u64>,
    /// The peer asked us to stop (STOP_SENDING), with its error code.
    pub stop_requested: Option<u64>,
    /// The limit at which STREAM_DATA_BLOCKED was last sent.
    pub blocked_at: Option<u64>,
    /// Streams with higher priorities send first (0 to start with).
    pub priority: i32,
    /// In the connection's [`SendQueue`].
    pub queued: bool,
}

/// The streams that may have something to send, highest priority first,
/// each priority's in turn (one packet each): a stream is queued when data,
/// its FIN, a loss or flow control credit gives it something to send, and
/// leaves when it has nothing more.
#[derive(Debug, Default)]
pub struct SendQueue {
    /// By priority, highest first.
    levels: Vec<(i32, VecDeque<StreamId>)>,
}

impl SendQueue {
    /// Queues `id` last among those of `priority`.
    pub fn push_back(&mut self, priority: i32, id: StreamId) {
        let at = self.level(priority);
        self.levels[at].1.push_back(id);
    }

    /// Queues `id` first among those of `priority`.
    pub fn push_front(&mut self, priority: i32, id: StreamId) {
        let at = self.level(priority);
        self.levels[at].1.push_front(id);
    }

    fn level(&mut self, priority: i32) -> usize {
        match self.levels.binary_search_by(|(p, _)| priority.cmp(p)) {
            Ok(at) => at,
            Err(_) => {
                // Empty levels stay for reuse, a handful at most.
                if self.levels.len() >= 8 {
                    self.levels.retain(|(_, q)| !q.is_empty());
                }
                let at = self
                    .levels
                    .binary_search_by(|(p, _)| priority.cmp(p))
                    .unwrap_err();
                self.levels.insert(at, (priority, VecDeque::new()));
                at
            }
        }
    }

    /// Takes `id` out of the queue of `priority`.
    pub fn remove(&mut self, priority: i32, id: StreamId) {
        if let Ok(at) = self.levels.binary_search_by(|(p, _)| priority.cmp(p)) {
            self.levels[at].1.retain(|&x| x != id);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.levels.iter().all(|(_, q)| q.is_empty())
    }

    pub fn clear(&mut self) {
        self.levels.clear();
    }

    /// Every queued stream, in the order they send.
    pub fn iter(&self) -> impl Iterator<Item = StreamId> + '_ {
        self.levels.iter().flat_map(|(_, q)| q.iter().copied())
    }

    /// The number of priorities with a queue.
    pub fn levels(&self) -> usize {
        self.levels.len()
    }

    /// How many are queued at the `level`-th priority from the top.
    pub fn len_at(&self, level: usize) -> usize {
        self.levels.get(level).map_or(0, |(_, q)| q.len())
    }

    /// The next stream of the `level`-th priority, and that priority.
    pub fn pop_at(&mut self, level: usize) -> Option<(i32, StreamId)> {
        let (p, q) = self.levels.get_mut(level)?;
        Some((*p, q.pop_front()?))
    }
}

impl Send {
    /// Whether nothing waits to be sent or acknowledged.
    pub fn is_quiet(&self) -> bool {
        self.buf.all_acked() && self.fin_acked == self.fin && !self.queued
    }

    /// The half of a connection at rest ([`Send::is_quiet`]).
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let Send {
            buf,
            max_data,
            fin,
            fin_sent,
            fin_acked,
            reset,
            stop_requested,
            blocked_at,
            priority,
            queued: _,
        } = self;
        buf.pack(p);
        p.u64(max_data);
        p.flags([fin, fin_sent, fin_acked]);
        for v in [reset, stop_requested, blocked_at] {
            p.option_u64(v);
        }
        p.i32(priority);
    }

    pub fn new(max_data: u64) -> Send {
        Send {
            max_data,
            ..Send::default()
        }
    }

    /// Room flow control leaves for new data.
    pub fn credit(&self) -> u64 {
        self.max_data.saturating_sub(self.buf.end())
    }

    /// MAX_STREAM_DATA from the peer; only raises. Whether it did.
    pub fn on_max_data(&mut self, max: u64) -> bool {
        let raised = max > self.max_data;
        self.max_data = self.max_data.max(max);
        raised
    }

    /// Whether the stream is done: everything and the FIN acknowledged, or
    /// reset.
    pub fn is_done(&self) -> bool {
        self.reset.is_some() || (self.fin_acked && self.buf.all_acked())
    }
}

/// The receiving half of a stream.
#[derive(Debug)]
pub struct Recv {
    asm: Assembler,
    /// The limit we advertised (MAX_STREAM_DATA).
    pub max_data: u64,
    /// The window we keep open ahead of the reader.
    window: u64,
    /// The final size, once a FIN or RESET_STREAM gave it.
    final_size: Option<u64>,
    /// The peer reset the stream, with its error code.
    pub reset: Option<u64>,
    /// A MAX_STREAM_DATA is due.
    pub max_data_due: bool,
    /// The application stopped reading (STOP_SENDING): what comes is
    /// thrown away, and the half is done once its final size is known.
    pub stopped: bool,
}

impl Recv {
    /// Whether everything received was read.
    pub fn is_quiet(&self) -> bool {
        self.asm.buffered() == 0
    }

    /// The half of a connection at rest ([`Recv::is_quiet`]).
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let Recv {
            asm,
            max_data,
            window,
            final_size,
            reset,
            max_data_due,
            stopped,
        } = self;
        asm.pack(p);
        p.u64s([max_data, window]);
        p.option_u64(final_size);
        p.option_u64(reset);
        p.flags([max_data_due, stopped]);
    }

    pub fn new(window: u64) -> Recv {
        Recv {
            asm: Assembler::new(),
            max_data: window,
            window,
            final_size: None,
            reset: None,
            max_data_due: false,
            stopped: false,
        }
    }

    /// The highest offset received plus one: what counts toward
    /// connection-level flow control.
    pub fn highest(&self) -> u64 {
        self.final_size.unwrap_or_else(|| self.asm.received_end())
    }

    /// A STREAM frame. Returns how much `highest` grew, for the
    /// connection's flow control.
    pub fn on_data(&mut self, offset: u64, data: &[u8], fin: bool) -> Result<u64, Error> {
        let end = offset + data.len() as u64;
        if end > self.max_data {
            return Err(err(
                code::FLOW_CONTROL_ERROR,
                "stream data beyond MAX_STREAM_DATA",
            ));
        }
        let before = self.highest();
        self.check_final(end, fin)?;
        if self.reset.is_some() {
            return Ok(0);
        }
        // The flow control check above already bounds the buffer.
        self.asm
            .insert(offset, data, u64::MAX)
            .map_err(|e| match e {
                Refused::Exceeded => err(code::FLOW_CONTROL_ERROR, "stream offset overflow"),
                // As quinn-proto: the peer did nothing a frame can name as
                // wrong, but its pieces cannot be held.
                Refused::Fragmented => err(code::INTERNAL_ERROR, "too many gaps in stream data"),
            })?;
        Ok(self.highest().saturating_sub(before))
    }

    fn check_final(&mut self, end: u64, fin: bool) -> Result<(), Error> {
        match self.final_size {
            Some(f) if end > f || (fin && end != f) => {
                Err(err(code::FINAL_SIZE_ERROR, "final size changed"))
            }
            None if fin && end < self.asm.received_end() => Err(err(
                code::FINAL_SIZE_ERROR,
                "final size below data received",
            )),
            None if fin => {
                self.final_size = Some(end);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// RESET_STREAM. Returns how much `highest` grew.
    pub fn on_reset(&mut self, error: u64, final_size: u64) -> Result<u64, Error> {
        if final_size > self.max_data {
            return Err(err(
                code::FLOW_CONTROL_ERROR,
                "final size beyond MAX_STREAM_DATA",
            ));
        }
        let before = self.highest();
        self.check_final(final_size, true)?;
        self.reset.get_or_insert(error);
        Ok(self.highest().saturating_sub(before))
    }

    /// Hands the next bytes in order to `f`; returns how many, so the
    /// connection can credit its own window.
    pub fn read(&mut self, f: impl FnMut(&[u8])) -> usize {
        let n = self.asm.read(f);
        // Open the window again once an eighth of it was consumed: a
        // sender held by a small window gets new credit within a round
        // trip, not once per half window (16 KiB windows over 30 ms: 38 s
        // for 10 MB with half, 23 s with an eighth, as quinn-proto).
        let read = self.asm.read_offset();
        if self.final_size.is_none() && self.max_data - read <= self.window - self.window / 8 {
            self.max_data = read + self.window;
            self.max_data_due = true;
        }
        n
    }

    /// Whether the reader got everything up to the FIN.
    pub fn is_finished(&self) -> bool {
        self.final_size == Some(self.asm.read_offset())
    }

    /// Whether nothing more will come or be read: everything was read,
    /// the peer reset the stream, or the application stopped reading and
    /// the final size is known.
    pub fn is_done(&self) -> bool {
        self.is_finished() || self.reset.is_some() || (self.stopped && self.final_size.is_some())
    }

    /// Bytes up to the final size that were never read: when the half
    /// goes, they come back to the connection's window.
    pub fn unread(&self) -> u64 {
        self.final_size
            .map_or(0, |f| f.saturating_sub(self.asm.read_offset()))
    }
}

/// Connection-level flow control (RFC 9000, 4.1).
#[derive(Debug)]
pub struct ConnFlow {
    /// Peer's MAX_DATA: the most we may send.
    pub send_max: u64,
    /// New stream bytes sent (each offset counted once).
    pub sent: u64,
    /// The MAX_DATA we advertised.
    pub recv_max: u64,
    /// Sum over streams of the highest offset received.
    pub received: u64,
    /// Bytes the application read.
    pub consumed: u64,
    window: u64,
    pub max_data_due: bool,
}

impl ConnFlow {
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let ConnFlow {
            send_max,
            sent,
            recv_max,
            received,
            consumed,
            window,
            max_data_due,
        } = self;
        p.u64s([send_max, sent, recv_max, received, consumed, window]);
        p.flags([max_data_due]);
    }

    pub fn new(send_max: u64, window: u64) -> ConnFlow {
        ConnFlow {
            send_max,
            sent: 0,
            recv_max: window,
            received: 0,
            consumed: 0,
            window,
            max_data_due: false,
        }
    }

    pub fn credit(&self) -> u64 {
        self.send_max.saturating_sub(self.sent)
    }

    /// MAX_DATA from the peer; only raises. Whether it did.
    pub fn on_max_data(&mut self, max: u64) -> bool {
        let raised = max > self.send_max;
        self.send_max = self.send_max.max(max);
        raised
    }

    /// A stream's highest offset grew by `n`.
    pub fn on_received(&mut self, n: u64) -> Result<(), Error> {
        self.received += n;
        if self.received > self.recv_max {
            return Err(err(code::FLOW_CONTROL_ERROR, "data beyond MAX_DATA"));
        }
        Ok(())
    }

    /// The application read `n` bytes. The window opens again once an
    /// eighth of it was consumed, as a stream's does.
    pub fn on_consumed(&mut self, n: u64) {
        self.consumed += n;
        if self.recv_max - self.consumed <= self.window - self.window / 8 {
            self.recv_max = self.consumed + self.window;
            self.max_data_due = true;
        }
    }
}

/// Stream counts of one direction (RFC 9000, 4.6).
#[derive(Debug)]
pub struct Limits {
    /// Streams we may open (peer's MAX_STREAMS).
    pub local_max: u64,
    /// Streams we opened.
    pub local_opened: u64,
    /// Streams the peer may open (our MAX_STREAMS).
    pub remote_max: u64,
    /// Streams the peer opened (the highest index + 1 seen).
    pub remote_opened: u64,
    /// Peer streams closed, for raising `remote_max` as they go.
    pub remote_closed: u64,
    /// Our initial allowance, kept open as streams close.
    remote_window: u64,
    pub max_streams_due: bool,
}

impl Limits {
    pub fn pack(&mut self, p: &mut Pack<'_>) {
        let Limits {
            local_max,
            local_opened,
            remote_max,
            remote_opened,
            remote_closed,
            remote_window,
            max_streams_due,
        } = self;
        p.u64s([local_max, local_opened, remote_max]);
        p.u64s([remote_opened, remote_closed, remote_window]);
        p.flags([max_streams_due]);
    }

    pub fn new(local_max: u64, remote_window: u64) -> Limits {
        Limits {
            local_max,
            local_opened: 0,
            remote_max: remote_window,
            remote_opened: 0,
            remote_closed: 0,
            remote_window,
            max_streams_due: false,
        }
    }

    /// Opens a stream of ours: its index, or `None` when the peer's limit
    /// is reached (STREAMS_BLOCKED is then due).
    pub fn open_local(&mut self) -> Option<u64> {
        if self.local_opened >= self.local_max {
            return None;
        }
        self.local_opened += 1;
        Some(self.local_opened - 1)
    }

    /// The peer used stream `index`: returns the indexes it opened with it
    /// (every lower one not yet seen opens too, RFC 9000 3.2).
    pub fn open_remote(&mut self, index: u64) -> Result<Range<u64>, Error> {
        if index >= self.remote_max {
            return Err(err(code::STREAM_LIMIT_ERROR, "stream beyond MAX_STREAMS"));
        }
        let opened = self.remote_opened..(index + 1).max(self.remote_opened);
        self.remote_opened = opened.end;
        self.raise(false);
        Ok(opened)
    }

    /// MAX_STREAMS from the peer; only raises.
    pub fn on_max_streams(&mut self, max: u64) {
        self.local_max = self.local_max.max(max.min(MAX_STREAMS));
    }

    /// A peer stream is fully closed: raise its allowance by one.
    pub fn on_remote_closed(&mut self) {
        self.remote_closed += 1;
        self.raise(false);
    }

    /// STREAMS_BLOCKED from the peer: whatever is held back goes now.
    pub fn on_blocked(&mut self) {
        self.raise(true);
    }

    /// MAX_STREAMS goes in batches, once an eighth of the window freed,
    /// but at once when the peer is that close to its limit (or says it
    /// is blocked): a batch held back from a peer that used its whole
    /// window, with nothing left to close, would hold it for good.
    fn raise(&mut self, now: bool) {
        let max = (self.remote_closed + self.remote_window).min(MAX_STREAMS);
        let batch = (self.remote_window / 8).max(1);
        let near = self.remote_opened + batch > self.remote_max;
        if max >= self.remote_max + batch || ((now || near) && max > self.remote_max) {
            self.remote_max = max;
            self.max_streams_due = true;
        }
    }
}

/// Bytes the peer could send on a stream: never more than a varint holds.
pub fn clamp(v: u64) -> u64 {
    v.min(varint::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_that_used_its_window_gets_every_stream_closed_back() {
        // 100 opened and closed, all at once: MAX_STREAMS batches by 12,
        // so 4 of them were held back, and the peer could never open its
        // second hundred.
        let mut l = Limits::new(0, 100);
        assert_eq!(l.open_remote(99).unwrap(), 0..100);
        for _ in 0..100 {
            l.on_remote_closed();
        }
        assert_eq!(l.remote_max, 196, "batched while the peer has room");
        for i in 100..196 {
            l.open_remote(i).unwrap();
        }
        assert_eq!(l.remote_max, 200, "near its limit, the rest goes");
        assert!(l.max_streams_due);
        // STREAMS_BLOCKED gets whatever is held back.
        let mut l = Limits::new(0, 100);
        l.open_remote(9).unwrap();
        l.on_remote_closed();
        assert_eq!(l.remote_max, 100);
        l.on_blocked();
        assert_eq!(l.remote_max, 101);
    }

    #[test]
    fn stream_ids_follow_rfc_9000_section_2_1() {
        assert_eq!(StreamId::new(Initiator::Client, Dir::Bi, 0).0, 0);
        assert_eq!(StreamId::new(Initiator::Server, Dir::Bi, 0).0, 1);
        assert_eq!(StreamId::new(Initiator::Client, Dir::Uni, 0).0, 2);
        assert_eq!(StreamId::new(Initiator::Server, Dir::Uni, 5).0, 23);
        let id = StreamId(23);
        assert_eq!(
            (id.initiator(), id.dir(), id.index()),
            (Initiator::Server, Dir::Uni, 5)
        );
    }

    fn collect(b: &SendBuf, r: Range<u64>) -> Vec<u8> {
        b.slices(r).flatten().copied().collect()
    }

    #[test]
    fn send_buffers_keep_chunks_until_acked() {
        let mut b = SendBuf::default();
        b.push(Bytes::from_static(b"hello "));
        b.push(Bytes::from_static(b"world"));
        assert_eq!(b.next_range(4, u64::MAX), Some(0..4));
        // Flow control stops new data at 8.
        assert_eq!(b.next_range(100, 8), Some(4..8));
        assert_eq!(b.next_range(100, 8), None);
        assert_eq!(collect(&b, 2..9), b"llo wor");
        b.on_acked(0..4);
        assert_eq!(b.unacked(), 7);
        b.on_lost(4..8);
        assert_eq!(b.next_range(2, 8), Some(4..6));
        assert_eq!(b.next_range(10, 8), Some(6..8));
        assert_eq!(b.next_range(10, 100), Some(8..11));
        b.on_acked(6..11);
        assert_eq!(collect(&b, 4..6), b"o ");
        b.on_acked(4..6);
        assert!(b.all_acked() && b.chunks.is_empty());
    }

    #[test]
    fn receive_flow_control_and_final_size() {
        let mut r = Recv::new(100);
        assert_eq!(r.on_data(0, &[1; 50], false), Ok(50));
        assert_eq!(r.on_data(90, &[2; 10], false), Ok(50));
        assert_eq!(
            r.on_data(95, &[3; 6], false).unwrap_err().code,
            code::FLOW_CONTROL_ERROR
        );
        // Reading an eighth of the window opens it again, not less.
        let mut small = Recv::new(100);
        small.on_data(0, &[0; 11], false).unwrap();
        small.read(|_| {});
        assert!(!small.max_data_due);
        small.on_data(11, &[0; 1], false).unwrap();
        small.read(|_| {});
        assert!(small.max_data_due && small.max_data == 112);
        let mut got = 0;
        assert_eq!(r.read(|p| got += p.len()), 50);
        assert!(r.max_data_due && r.max_data == 150);
        // FIN at 120, then data past it or another final size: errors.
        assert_eq!(r.on_data(110, &[4; 10], true), Ok(20));
        assert_eq!(
            r.on_data(115, &[4; 10], false).unwrap_err().code,
            code::FINAL_SIZE_ERROR
        );
        assert_eq!(r.on_reset(0, 119).unwrap_err().code, code::FINAL_SIZE_ERROR);
        assert_eq!(r.on_reset(7, 120), Ok(0));
        assert_eq!(r.reset, Some(7));
        // A FIN below data already received.
        let mut r = Recv::new(100);
        r.on_data(0, &[0; 20], false).unwrap();
        assert_eq!(
            r.on_data(0, &[0; 10], true).unwrap_err().code,
            code::FINAL_SIZE_ERROR
        );
        // A complete stream.
        let mut r = Recv::new(100);
        r.on_data(0, b"abc", true).unwrap();
        let mut out = Vec::new();
        r.read(|p| out.extend_from_slice(p));
        assert!(r.is_finished() && out == b"abc");
    }

    #[test]
    fn connection_flow_control() {
        let mut c = ConnFlow::new(1000, 100);
        assert_eq!(c.credit(), 1000);
        c.on_received(60).unwrap();
        c.on_received(40).unwrap();
        assert_eq!(c.on_received(1).unwrap_err().code, code::FLOW_CONTROL_ERROR);
        let mut c = ConnFlow::new(0, 100);
        c.on_received(80).unwrap();
        c.on_consumed(11);
        assert!(!c.max_data_due);
        c.on_consumed(1);
        assert!(c.max_data_due && c.recv_max == 112);
        c.max_data_due = false;
        c.on_consumed(48);
        assert!(c.max_data_due && c.recv_max == 160);
        c.on_max_data(500);
        c.on_max_data(10);
        assert_eq!(c.credit(), 500);
    }

    #[test]
    fn stream_limits() {
        let mut l = Limits::new(2, 4);
        assert_eq!(
            (l.open_local(), l.open_local(), l.open_local()),
            (Some(0), Some(1), None)
        );
        l.on_max_streams(3);
        assert_eq!(l.open_local(), Some(2));
        // The peer opening index 2 opens 0, 1 and 2.
        assert_eq!(l.open_remote(2), Ok(0..3));
        assert_eq!(l.open_remote(1), Ok(3..3));
        assert_eq!(l.open_remote(4).unwrap_err().code, code::STREAM_LIMIT_ERROR);
        l.on_remote_closed();
        assert!(l.max_streams_due && l.remote_max == 5);
        assert_eq!(l.open_remote(4), Ok(3..5));
    }
}
