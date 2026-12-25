//! Streams (RFC 9000, sections 2-4): IDs, the send and receive halves with
//! their flow control, connection-level flow control, and stream limits.
//!
//! Send data is held as the `Bytes` the application handed over (a
//! `write_chunk` costs no copy until the frame is written into the packet)
//! and kept until acknowledged, so lost ranges can go again.

use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Range;

use bytes::Bytes;

use super::assemble::{Assembler, Refused};
use super::frame::{code, MAX_STREAMS};
use super::pack::Pack;
use super::ranges::{shed, RangeSet};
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

/// What is kept for each stream, by its ID. A small request looks its
/// stream up a dozen times and more, so this has to be cheap.
pub(crate) type StreamMap<T> = HashMap<StreamId, T, BuildHasherDefault<IdHasher>>;

/// The hasher of stream IDs, of a connection's own counters and of the
/// connection IDs made here: a multiply, the high half of the product
/// first, where every bit of the ID counts. Not keyed: a peer opens its
/// streams in order, no more at once than it is allowed, so the worst it
/// can pick to leave open costs a lookup a walk over that many.
#[derive(Default)]
pub(crate) struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for part in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..part.len()].copy_from_slice(part);
            self.write_u64(u64::from_le_bytes(word));
        }
    }

    fn write_u8(&mut self, n: u8) {
        self.write_u64(n.into());
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(n.into());
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0 ^ n)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(32);
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

/// Takes `id` out, and gives back the room of a burst of streams once it
/// is over: the map of an idle connection does not stay as large as its
/// busiest moment.
pub(crate) fn remove_stream<T>(map: &mut StreamMap<T>, id: StreamId) -> Option<T> {
    let gone = map.remove(&id);
    if map.capacity() > 28 && map.len() < map.capacity() / 8 {
        map.shrink_to(map.capacity() / 4);
    }
    gone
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
    /// The first chunk, which starts at `base`; empty when there is none.
    /// In place, as a small request or answer is one chunk.
    head: Bytes,
    /// The chunks after it, in order, each with its offset.
    rest: VecDeque<(u64, Bytes)>,
    /// The chunk the last frame ended in, `head` being 0: the next one
    /// mostly starts there.
    cursor: usize,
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
            head: _,
            rest: _,
            cursor: _,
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
            let at = self.end;
            self.end += data.len() as u64;
            if self.head.is_empty() {
                self.head = data;
            } else {
                self.rest.push_back((at, data));
            }
        }
    }

    /// The chunk of that number, and its offset.
    fn chunk(&self, i: usize) -> Option<(u64, &Bytes)> {
        match i.checked_sub(1) {
            None => (!self.head.is_empty()).then_some((self.base, &self.head)),
            Some(i) => self.rest.get(i).map(|(at, c)| (*at, c)),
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

    /// Where [`SendBuf::next_range`] starts, if it has one.
    pub fn next_start(&self) -> u64 {
        self.lost.min().unwrap_or(self.next)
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
    pub fn slices(&mut self, range: Range<u64>) -> impl Iterator<Item = &[u8]> {
        let first = self.chunk_at(range.start);
        // Found from the end the frame will have: a buffer of many small
        // writes is walked once as it is sent, not once for each packet.
        self.cursor = first;
        while let Some((at, c)) = self.chunk(self.cursor) {
            if at + c.len() as u64 >= range.end {
                break;
            }
            self.cursor += 1;
        }
        let head = (first == 0).then_some((self.base, &self.head));
        let rest = self.rest.range(first.saturating_sub(1)..);
        head.into_iter()
            .chain(rest.map(|(at, c)| (*at, c)))
            .take_while(move |(at, _)| *at < range.end)
            .map(move |(at, c)| {
                let lo = range.start.saturating_sub(at) as usize;
                let hi = (range.end - at).min(c.len() as u64) as usize;
                &c[lo.min(hi)..hi]
            })
    }

    /// The index of the chunk that holds the byte at `offset`.
    fn chunk_at(&self, offset: u64) -> usize {
        let holds = |i: usize| {
            self.chunk(i)
                .is_some_and(|(at, c)| (at..at + c.len() as u64).contains(&offset))
        };
        // In order: the chunk the last frame ended in, or the next.
        for i in [self.cursor, self.cursor + 1] {
            if holds(i) {
                return i;
            }
        }
        self.rest.partition_point(|(at, _)| *at <= offset)
    }

    pub fn on_acked(&mut self, range: Range<u64>) {
        let done = if self.acked.is_empty() && range.start <= self.base {
            // In order, as almost always.
            range.end
        } else {
            self.acked.insert(range);
            self.acked.contiguous_from(self.base)
        };
        let done = done.min(self.end);
        if done <= self.base {
            return;
        }
        while !self.head.is_empty() {
            let end = self.base + self.head.len() as u64;
            if done < end {
                let _ = self.head.split_to((done - self.base) as usize);
                self.base = done;
                break;
            }
            self.base = end;
            self.head = self.rest.pop_front().map_or(Bytes::new(), |(_, c)| c);
            self.cursor = self.cursor.saturating_sub(1);
        }
        shed!(self.rest);
        self.acked.remove_below(self.base);
        self.lost.remove_below(self.base);
    }

    /// A frame carrying `range` was lost: what is not acknowledged since
    /// goes again.
    pub fn on_lost(&mut self, range: Range<u64>) {
        let mut at = range.start.max(self.base);
        for a in self.acked.iter_from(at) {
            if a.start >= range.end {
                break;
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

    /// Lets go of everything queued, sent or not: only the offset sending
    /// got to is left, the stream's final size. Returns how many bytes
    /// were held.
    fn clear(&mut self) -> u64 {
        let held = self.unacked();
        *self = SendBuf {
            base: self.next,
            end: self.next,
            next: self.next,
            ..SendBuf::default()
        };
        held
    }

    /// Whether every byte queued was acknowledged.
    pub fn all_acked(&self) -> bool {
        self.base == self.end
    }
}

/// Whether the peer was told that a limit of its holds us up (RFC 9000, 4.1
/// and 4.6): once for each limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Blocked {
    #[default]
    No,
    Due,
    Told,
}

impl Blocked {
    fn pack(&mut self, p: &mut Pack<'_>) {
        let mut hit = *self != Blocked::No;
        let mut told = *self == Blocked::Told;
        p.flags([&mut hit, &mut told]);
        *self = match (hit, told) {
            (false, _) => Blocked::No,
            (true, false) => Blocked::Due,
            (true, true) => Blocked::Told,
        };
    }

    /// The limit holds something up. Whether that is news.
    pub fn hit(&mut self) -> bool {
        let news = *self == Blocked::No;
        if news {
            *self = Blocked::Due;
        }
        news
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
    /// The peer acknowledged it.
    pub reset_acked: bool,
    /// The application finished or reset the stream. One the peer asked to
    /// stop is reset at once, but goes only when the application, too, is
    /// done with it.
    pub let_go: bool,
    /// The peer asked us to stop (STOP_SENDING), with its error code.
    pub stop_requested: Option<u64>,
    /// It asked in a packet that is being read, or before: once is enough.
    pub stop_heard: bool,
    /// Streams with higher priorities send first (0 to start with).
    pub priority: i32,
    /// In the connection's [`SendQueue`].
    pub queued: bool,
    /// STREAM_DATA_BLOCKED with `max_data`.
    pub blocked: Blocked,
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
    /// Queues stream `id`, whose half `s` may have something to send now.
    pub fn queue(&mut self, id: StreamId, s: &mut Send) {
        if !s.queued && s.reset.is_none() {
            s.queued = true;
            self.push_back(s.priority, id);
        }
    }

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

    /// Whether `f` holds for a queued stream, asked in the order they send.
    pub fn any(&self, mut f: impl FnMut(StreamId) -> bool) -> bool {
        self.levels.iter().any(|(_, q)| q.iter().any(|&id| f(id)))
    }

    /// Every queued stream, in the order they send.
    #[cfg(test)]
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
        let id = q.pop_front()?;
        shed!(q);
        Some((*p, id))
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
            reset_acked,
            let_go,
            stop_requested,
            stop_heard,
            priority,
            queued: _,
            blocked,
        } = self;
        buf.pack(p);
        p.u64(max_data);
        p.flags([fin, fin_sent, fin_acked, reset_acked, let_go, stop_heard]);
        blocked.pack(p);
        p.option_u64(reset);
        p.option_u64(stop_requested);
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
        if raised {
            self.max_data = max;
            self.blocked = Blocked::No;
        }
        raised
    }

    /// Abandons the stream with `error`: what is queued goes. Returns how
    /// many bytes that was; `None` if it was reset before, or is over: the
    /// peer has everything (RFC 9000, 3.1).
    pub fn abandon(&mut self, error: u64) -> Option<u64> {
        if self.reset.is_some() || self.is_over() {
            return None;
        }
        self.reset = Some(error);
        Some(self.buf.clear())
    }

    /// Whether the peer has it all: everything and the FIN acknowledged, or
    /// the reset.
    pub fn is_over(&self) -> bool {
        if self.reset.is_some() {
            self.reset_acked
        } else {
            self.fin_acked && self.buf.all_acked()
        }
    }

    /// Whether nothing needs this half any more, on either side.
    pub fn is_done(&self) -> bool {
        self.is_over() && self.let_go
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
    /// The application was told of it.
    pub reset_seen: bool,
    /// The application read up to the FIN.
    end_seen: bool,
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
            reset_seen,
            end_seen,
            max_data_due,
            stopped,
        } = self;
        asm.pack(p);
        p.u64s([max_data, window]);
        p.option_u64(final_size);
        p.option_u64(reset);
        p.flags([reset_seen, end_seen, max_data_due, stopped]);
    }

    pub fn new(window: u64) -> Recv {
        Recv {
            asm: Assembler::new(),
            max_data: window,
            window,
            final_size: None,
            reset: None,
            reset_seen: false,
            end_seen: false,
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
    /// connection's flow control, and whether the data was kept: with too
    /// many gaps waiting it is not, and must come again.
    pub fn on_data(&mut self, offset: u64, data: &[u8], fin: bool) -> Result<(u64, bool), Error> {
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
            return Ok((0, true));
        }
        // The flow control check above already bounds the buffer.
        let kept = match self.asm.insert(offset, data, u64::MAX) {
            Ok(()) => true,
            Err(Refused::Fragmented) => false,
            Err(Refused::Exceeded) => {
                return Err(err(code::FLOW_CONTROL_ERROR, "stream offset overflow"))
            }
        };
        Ok((self.highest().saturating_sub(before), kept))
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
                // More credit is of no use to it (RFC 9000, 13.3).
                self.max_data_due = false;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// RESET_STREAM. Returns how much `highest` grew, and how much of the
    /// connection's window is free again: what was not read is thrown away
    /// (RFC 9000, 3.2 and 3.5).
    pub fn on_reset(&mut self, error: u64, final_size: u64) -> Result<(u64, u64), Error> {
        if final_size > self.max_data {
            return Err(err(
                code::FLOW_CONTROL_ERROR,
                "final size beyond MAX_STREAM_DATA",
            ));
        }
        let before = self.highest();
        let finished = self.is_finished();
        self.check_final(final_size, true)?;
        if finished {
            // The application read it to its end: too late (RFC 9000, 3.2).
            return Ok((0, 0));
        }
        self.reset.get_or_insert(error);
        let unread = final_size.saturating_sub(self.asm.read_offset());
        self.asm.skip_to(final_size);
        Ok((self.highest().saturating_sub(before), unread))
    }

    /// Hands the next bytes in order to `f`; returns how many, so the
    /// connection can credit its own window.
    pub fn read(&mut self, f: impl FnMut(&[u8])) -> usize {
        let n = self.asm.read(f);
        self.end_seen = self.is_finished();
        self.open_window();
        n
    }

    /// [`Recv::read`], as one piece of its own.
    pub fn read_bytes(&mut self) -> Option<Bytes> {
        let b = self.asm.read_bytes();
        self.end_seen = self.is_finished();
        self.open_window();
        b
    }

    fn open_window(&mut self) {
        // Open the window again once an eighth of it was consumed: a
        // sender held by a small window gets new credit within a round
        // trip, not once per half window (16 KiB windows over 30 ms: 38 s
        // for 10 MB with half, 23 s with an eighth, as quinn-proto).
        let read = self.asm.read_offset();
        if self.final_size.is_none() && is_due(self.window, self.max_data - read) {
            self.max_data = read + self.window;
            self.max_data_due = true;
        }
    }

    /// The peer lost what we last told it of its credit: it hears it again,
    /// unless the final size is known (RFC 9000, 13.3). Whether that is
    /// due now, and was not.
    pub fn on_credit_lost(&mut self) -> bool {
        let again = self.final_size.is_none() && !self.max_data_due;
        self.max_data_due |= again;
        again
    }

    /// Whether the reader got everything up to the FIN.
    pub fn is_finished(&self) -> bool {
        self.reset.is_none() && self.final_size == Some(self.asm.read_offset())
    }

    /// Whether the final size is known and everything up to it came or will
    /// never come.
    pub fn is_over(&self) -> bool {
        self.is_finished() || self.reset.is_some()
    }

    /// Whether nothing needs this half any more, on either side: the
    /// application read it to its end, or the final size is known and it
    /// stopped reading or knows of the reset. Until then a stream the peer opened
    /// counts against the limit it was given: one that is opened and reset
    /// again and again does not get past what the application takes (the
    /// QUIC form of CVE-2023-44487).
    pub fn is_done(&self) -> bool {
        self.end_seen || (self.final_size.is_some() && (self.stopped || self.reset_seen))
    }

    /// Bytes up to the final size that were never read: when the half
    /// goes, they come back to the connection's window.
    pub fn unread(&self) -> u64 {
        self.final_size
            .map_or(0, |f| f.saturating_sub(self.asm.read_offset()))
    }
}

/// Whether an eighth of a window was consumed since the peer was told of
/// it, `left` of it being left: at least a byte, or a window of less than
/// eight is always due and what waits for it to become so never comes.
fn is_due(window: u64, left: u64) -> bool {
    left <= window - (window / 8).max(1).min(window)
}

/// Connection-level flow control (RFC 9000, 4.1).
#[derive(Debug)]
pub struct ConnFlow {
    /// Peer's MAX_DATA: the most we may send.
    pub send_max: u64,
    /// New stream bytes sent (each offset counted once).
    pub sent: u64,
    /// DATA_BLOCKED with `send_max`.
    pub blocked: Blocked,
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
            blocked,
            recv_max,
            received,
            consumed,
            window,
            max_data_due,
        } = self;
        p.u64s([send_max, sent, recv_max, received, consumed, window]);
        blocked.pack(p);
        p.flags([max_data_due]);
    }

    pub fn new(send_max: u64, window: u64) -> ConnFlow {
        ConnFlow {
            send_max,
            sent: 0,
            blocked: Blocked::No,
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
        if raised {
            self.send_max = max;
            self.blocked = Blocked::No;
        }
        raised
    }

    /// A stream's highest offset grew by `n`.
    pub fn on_received(&mut self, n: u64) -> Result<(), Error> {
        self.received += n;
        if self.received > self.recv_max {
            return Err(err(code::FLOW_CONTROL_ERROR, "data beyond MAX_DATA"));
        }
        self.open_if_used_up();
        Ok(())
    }

    /// The application read `n` bytes. The window opens again once an
    /// eighth of it was consumed, as a stream's does.
    pub fn on_consumed(&mut self, n: u64) {
        self.consumed += n;
        // (More than `recv_max` if a peer sent past it: the connection is
        // closing then.)
        if is_due(self.window, self.recv_max.saturating_sub(self.consumed)) {
            self.recv_max = self.consumed + self.window;
            self.max_data_due = true;
        }
        self.open_if_used_up();
    }

    /// A peer that used up the window gets what is free of it at once,
    /// however little: with the rest on streams nobody reads, an eighth
    /// may never be consumed, and the others would wait for good.
    fn open_if_used_up(&mut self) {
        let max = self.consumed + self.window;
        if self.received >= self.recv_max && max > self.recv_max {
            self.recv_max = max;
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
    /// STREAMS_BLOCKED with `local_max`.
    pub blocked: Blocked,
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
            blocked,
            remote_max,
            remote_opened,
            remote_closed,
            remote_window,
            max_streams_due,
        } = self;
        p.u64s([local_max, local_opened, remote_max]);
        blocked.pack(p);
        p.u64s([remote_opened, remote_closed, remote_window]);
        p.flags([max_streams_due]);
    }

    pub fn new(local_max: u64, remote_window: u64) -> Limits {
        Limits {
            local_max,
            local_opened: 0,
            blocked: Blocked::No,
            remote_max: remote_window,
            remote_opened: 0,
            remote_closed: 0,
            remote_window,
            max_streams_due: false,
        }
    }

    /// Opens a stream of ours: its index, or `None` when the peer's limit
    /// is reached.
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
        let max = max.min(MAX_STREAMS);
        if max > self.local_max {
            self.local_max = max;
            self.blocked = Blocked::No;
        }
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

    fn collect(b: &mut SendBuf, r: Range<u64>) -> Vec<u8> {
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
        assert_eq!(collect(&mut b, 2..9), b"llo wor");
        b.on_acked(0..4);
        assert_eq!(b.unacked(), 7);
        b.on_lost(4..8);
        assert_eq!(b.next_range(2, 8), Some(4..6));
        assert_eq!(b.next_range(10, 8), Some(6..8));
        assert_eq!(b.next_range(10, 100), Some(8..11));
        b.on_acked(6..11);
        assert_eq!(collect(&mut b, 4..6), b"o ");
        b.on_acked(4..6);
        assert!(b.all_acked() && b.head.is_empty() && b.rest.is_empty());
    }

    /// What is acknowledged does not go again, whichever was heard of first.
    /// A connection asks for neither order today: it ignores an ACK of a
    /// packet it has declared lost (`Space::on_ack`), and bytes are in one
    /// packet at a time.
    #[test]
    fn acknowledged_bytes_do_not_go_again() {
        let sent = || {
            let mut b = SendBuf::default();
            b.push(Bytes::from(vec![7; 100]));
            assert_eq!(b.next_range(100, u64::MAX), Some(0..100));
            b
        };
        // The ACK comes after the loss.
        let mut b = sent();
        b.on_lost(0..60);
        b.on_acked(0..60);
        assert!(!b.has_lost());
        assert_eq!(b.next_range(100, u64::MAX), None);
        // It comes before: the copy is lost after the first arrived.
        let mut b = sent();
        b.on_acked(0..40);
        b.on_acked(70..80);
        b.on_lost(20..90);
        assert_eq!(b.next_range(100, u64::MAX), Some(40..70));
        assert_eq!(b.next_range(100, u64::MAX), Some(80..90));
        b.on_lost(75..85);
        assert_eq!(b.next_range(100, u64::MAX), Some(80..85));
        assert_eq!(b.next_range(100, u64::MAX), None);
    }

    /// A stream stands in the queue once, however often it is woken.
    #[test]
    fn a_stream_is_queued_once() {
        let (mut queue, mut s) = (SendQueue::default(), Send::new(100));
        for _ in 0..3 {
            queue.queue(StreamId(4), &mut s);
        }
        assert_eq!(queue.len_at(0), 1);
        // Not one that was reset (RFC 9000, 3.1).
        let mut reset = Send::new(100);
        reset.abandon(1);
        queue.queue(StreamId(8), &mut reset);
        assert_eq!(queue.iter().count(), 1);
    }

    /// Writes of any size, sent in frames of any size, acknowledged and lost
    /// in any order: what goes out for an offset is always the byte written
    /// there, and nothing is left at the end.
    #[test]
    fn a_send_buffer_gives_out_what_was_written() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = move |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        for _ in 0..200 {
            let mut b = SendBuf::default();
            let mut flying: Vec<Range<u64>> = Vec::new();
            let mut written = 0;
            while written < 2000 || !b.all_acked() {
                if written < 2000 && random(3) == 0 {
                    let n = random(90);
                    b.push((written..written + n).map(|i| i as u8).collect());
                    written += n;
                }
                if let Some(r) = b.next_range(1 + random(120), u64::MAX) {
                    let want: Vec<_> = r.clone().map(|i| i as u8).collect();
                    assert_eq!(collect(&mut b, r.clone()), want, "{r:?} of {b:?}");
                    flying.push(r);
                }
                if !flying.is_empty() && random(2) == 0 {
                    let r = flying.swap_remove(random(flying.len() as u64) as usize);
                    match random(3) {
                        0 => b.on_lost(r),
                        _ => b.on_acked(r),
                    }
                }
            }
            assert_eq!((b.end(), b.unacked()), (written, 0));
            assert!(b.head.is_empty() && b.rest.is_empty());
        }
    }

    /// The map is as large as what is in it calls for, also after a burst.
    #[test]
    fn a_stream_map_shrinks_after_a_burst() {
        let mut m = StreamMap::default();
        let ids = |r: Range<u64>| r.map(|i| StreamId::new(Initiator::Client, Dir::Bi, i));
        for id in ids(0..1000) {
            m.insert(id, id.0);
        }
        for id in ids(0..1000).filter(|id| id.index() % 300 != 0) {
            assert_eq!(remove_stream(&mut m, id), Some(id.0));
        }
        assert!(m.capacity() <= 56, "room for {}", m.capacity());
        assert!(ids(0..4).map(|i| 300 * i.index()).all(|i| {
            let id = StreamId::new(Initiator::Client, Dir::Bi, i);
            m.get(&id) == Some(&id.0)
        }));
    }

    #[test]
    fn receive_flow_control_and_final_size() {
        let mut r = Recv::new(100);
        assert_eq!(r.on_data(0, &[1; 50], false), Ok((50, true)));
        assert_eq!(r.on_data(90, &[2; 10], false), Ok((50, true)));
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
        assert_eq!(r.on_data(110, &[4; 10], true), Ok((20, true)));
        assert_eq!(
            r.on_data(115, &[4; 10], false).unwrap_err().code,
            code::FINAL_SIZE_ERROR
        );
        assert_eq!(r.on_reset(0, 119).unwrap_err().code, code::FINAL_SIZE_ERROR);
        assert_eq!(r.on_reset(7, 120), Ok((0, 70)));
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
        // Read to its end, it takes no reset any more (RFC 9000, 3.2).
        assert!(r.is_over() && r.is_done());
        assert_eq!(r.on_reset(7, 3), Ok((0, 0)));
        assert_eq!(r.reset, None);
        // One nobody reads stays until its final size, which counts in the
        // connection's window, is known, and that is under the limit as
        // data is (4.5).
        let mut r = Recv::new(100);
        r.stopped = true;
        assert!(!r.is_over() && !r.is_done());
        assert_eq!(
            r.on_reset(7, 101).unwrap_err().code,
            code::FLOW_CONTROL_ERROR
        );
        assert_eq!(r.on_reset(7, 100), Ok((100, 100)));
        assert!(r.is_over() && r.is_done());
        assert_eq!(r.unread(), 0);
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
