//! HTTP/2 server connections (RFC 9113).
//!
//! One task per connection, as for HTTP/1.1. The task reads frames, keeps
//! the state of every stream, runs the handlers of the streams itself (each
//! on the heap, polled when its own waker fires) and writes frames, one
//! write per turn of its loop.
//!
//! The protocol lives in [`Session`], which turns received bytes into
//! frames to send and handler calls to make; [`serve`] is the loop around
//! it that does the I/O, runs the handlers and keeps time.
//!
//! Every resource a client can make the server hold is bounded:
//!
//! * streams at once: `max_concurrent_streams` (beyond it, `REFUSED_STREAM`);
//! * request bodies: by the flow-control windows the server grants. Each
//!   stream starts with 256 KiB, so that an ordinary body needs no round
//!   trip for more, and the connection's window (1 MiB) bounds them all: it
//!   comes back only while the bodies held stay within a budget (the larger
//!   of `max_body_size` and 1 MiB). If bodies side by side use it up, the
//!   connection turns tight (see `FirstWindow`): streams start without a
//!   window and get one as the budget allows, beyond which only the oldest
//!   stream still receiving gets more, so that bodies are served in turn
//!   instead of piling up `max_concurrent_streams` times over. A stream whose
//!   handler reads its body as it arrives gets more only as the handler takes
//!   it, and keeps a small share of its own whatever the others hold, so
//!   every stream that is read goes on (many long-lived streams on one
//!   connection, as with gRPC);
//! * response bodies: handlers run while the response bytes the
//!   connection holds (answered, not sent yet) are within the same budget.
//!   Past it, a client that does not take what it asked for keeps the
//!   connection's other handlers waiting, as a client that does not read
//!   its HTTP/1.1 connection does, instead of making the server hold
//!   `max_concurrent_streams` answers at once;
//! * handler panics: a handler that panics gets its stream answered with
//!   `500` (or reset, if its answer had begun); the connection and its
//!   other streams go on;
//! * header blocks: `max_head_size`, encoded and decoded, and no frame of
//!   another stream may interleave (the CONTINUATION flood). What the
//!   decoded heads of all streams hold, past 4 KiB each, counts against
//!   the worker's budget for requests (`max_buffered_request_bytes`): a
//!   stream whose head does not fit is refused (the HTTP/2 Bomb, which
//!   names a 4 KiB field with one byte on every stream it may open);
//! * frames that do no work (PING, SETTINGS, PRIORITY, empty DATA or
//!   CONTINUATION, WINDOW_UPDATE with nothing to send beyond ten for each
//!   DATA frame sent, frames for streams already closed, unknown types)
//!   and streams reset by the client or
//!   refused: two budgets that refill over time. A client that overdraws
//!   one gets `ENHANCE_YOUR_CALM` (the rapid-reset and flood attacks);
//! * answers to PING and SETTINGS: no input is read while too much output
//!   waits, so a client that does not read cannot make the server buffer;
//! * time: `request_timeout` for a request (and for each piece of a
//!   streamed body), `write_timeout` for each write and for a stream that
//!   the client's flow control keeps from sending, `idle_timeout` with no
//!   stream open.

use std::any::TypeId;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::mem;
use std::net::SocketAddr;
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use giong::error::Code;
use giong::net::TcpStream;
use giong::observe::RequestTrace;
use giong::shelf::Record;
use giong::time::{turn_clock, Alarm, Rang};

use super::frame::{self, Head, Reason, PREFACE};
use super::hpack::{Decoder, Encoder, Index, Known, TABLE_SIZE};
use super::request::{Builder, Built, TrailerBlock};
use super::wake::Wakers;
use crate::body::{Failure, Next, Piece, Pipe, RateClock, StreamBody};
use crate::budget::{self, Charge};
use crate::heap::HeapFuture;
use crate::park::Reserved;
use crate::request::{BodyBytes, Request};
use crate::response::{Body, FileBody, Response};
use crate::server::{
    catching, drop_quietly, give_buffer, take_buffer, Config, Handler, Slot, Transport,
    GATHER_ROUNDS,
};
use crate::spread::Handlers;
use crate::stall::Stall;
use crate::trailers::Trailers;

/// How long the client has to acknowledge our SETTINGS before the
/// connection ends with `SETTINGS_TIMEOUT` (RFC 9113, section 6.5.3).
/// Until then it is treated as not knowing our limits, which costs more
/// to serve: a client must not keep that state.
const SETTINGS_ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// Stream windows moved by SETTINGS frames, in every session: what
/// `h2::tests` counts to see that a frame moves them once.
#[cfg(test)]
pub(crate) static WINDOW_MOVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The window a stream starts with, and is topped up to while it receives a
/// body and the connection's body budget allows (see also `FirstWindow`).
const STREAM_WINDOW: u32 = 256 * 1024;
/// The same for a body that arrives alone on its connection, and that its
/// handler, if it reads it as a stream, takes as it comes: a client sends at
/// most a window per round trip, and 256 KiB over 50 ms is 5 MB/s.
const WIDE_WINDOW: u32 = CONN_WINDOW;
/// The connection's receive window.
const CONN_WINDOW: u32 = 1024 * 1024;
/// How long a connection stays tight at least, so that one whose client
/// sends burst after burst of large bodies does not change its SETTINGS for
/// each of them.
const TIGHT_FOR: Duration = Duration::from_secs(1);
/// The least window kept for each body its handler reads as a stream.
const MIN_SHARE: u32 = 4 * 1024;
/// Largest frame we accept (`SETTINGS_MAX_FRAME_SIZE`, left at its default).
const MAX_FRAME: usize = frame::DEFAULT_FRAME_SIZE;
/// Largest DATA frame we send.
const DATA_FRAME: usize = 16 * 1024;
/// DATA frames are added to the output until it holds this much.
const OUT_HIGH: usize = 64 * 1024;
/// Short answers, whose bytes held in memory fit in one DATA frame (and the
/// ends of streams), are added until the output holds this much: with one
/// write in flight, the answers to a burst of short requests cut at
/// `OUT_HIGH` each waited a turn of the worker for the next write. The bytes
/// in the output count against the connection's budget for responses until
/// they are written, so the connection holds no more than before.
const OUT_SHORT_HIGH: usize = 768 * 1024;
/// How many times in a row the connection polls the handlers that were
/// woken while it polled them, before it lets the rest of the worker run.
const ROUNDS_PER_TURN: usize = 32;
/// With this much output waiting, input is not read: a client that sends
/// PINGs and SETTINGS without reading the answers stops being read.
const OUT_PAUSE: usize = 256 * 1024;
/// How much of a file body is read at a time.
const FILE_PIECE: u64 = 64 * 1024;
/// Streams recently closed, remembered to answer late frames correctly.
const CLOSED_MEMORY: usize = 64;
/// Frames that do no work: a burst, and the rate at which it refills.
const CHEAP_BURST: u32 = 1_000;
const CHEAP_PER_SEC: u32 = 500;
/// WINDOW_UPDATE frames with nothing left to send that each DATA frame sent
/// pays for (see `late_window_update`). Go's net/http gives window back for
/// every 4 KiB it reads, on the stream and on the connection: 8 frames for
/// one DATA frame of 16 KiB. Envoy allows 10 as well.
const WINDOW_UPDATES_PER_DATA: u32 = 10;
/// After an error, how long the connection keeps reading (and discarding)
/// so that the client sees the GOAWAY rather than a reset.
const ERROR_LINGER: Duration = Duration::from_secs(1);
/// How long an idle connection keeps the memory for its streams (slots,
/// wakers, queues, the header buffer) after its last stream closed, so that
/// requests following one another allocate none of it again. Only once
/// requests have been seen to follow one another within this time (see
/// `Session::warm`): a connection that makes one request and then sits idle,
/// as thousands of them do when they open together, gives the memory back at
/// once, or it would be held for all of them at the same time and stay in
/// the process's resident memory after it was freed.
const KEEP_STREAMS: Duration = Duration::from_secs(1);
/// A connection that was parked for less than this many times `park_after`
/// saved little memory for the work of a park, about a quarter of what a
/// short request takes: from then on it is patient, and waits
/// `PATIENT_PARK` times `park_after` before it parks. One with a request
/// every few seconds so parks once and then stays in its task; one that is
/// left alone for long parks all the same, if later, and is back to
/// `park_after` after that.
const BACK_SOON: u32 = 8;
/// More than `BACK_SOON` and the first wait: a connection whose requests come
/// at regular times is then either parked for `BACK_SOON` in every pause or
/// in none.
const PATIENT_PARK: u32 = 10;

/// The larger of `max_body_size` and 1 MiB: what one connection may hold of
/// request bodies, and of responses not sent yet (over HTTP/3 too).
pub(crate) fn budget(cfg: &Config) -> u64 {
    match cfg.http2_budget {
        0 => (cfg.max_body_size as u64).max(1 << 20),
        set => set,
    }
}

/// Most room a connection's buffers have for bodies announced and not here
/// yet.
const ROOM_AHEAD: usize = 4 * 1024 * 1024;

/// The window the budget keeps, on a tight connection, for each body that its
/// handler reads as a stream: half the budget shared among
/// `max_concurrent_streams`, within `MIN_SHARE` and the protocol's 64 KiB.
fn share(cfg: &Config) -> u32 {
    let share = budget(cfg) / 2 / u64::from(cfg.max_concurrent_streams.max(1));
    share.clamp(u64::from(MIN_SHARE), u64::from(frame::DEFAULT_WINDOW)) as u32
}

/// An error that ends the connection: answered with GOAWAY.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ConnError {
    reason: Reason,
    code: Code,
    detail: &'static str,
}

fn protocol(detail: &'static str) -> ConnError {
    ConnError {
        reason: Reason::Protocol,
        code: Code::Http2Protocol,
        detail,
    }
}

fn frame_size(detail: &'static str) -> ConnError {
    ConnError {
        reason: Reason::FrameSize,
        code: Code::Http2Protocol,
        detail,
    }
}

fn flow_control(detail: &'static str) -> ConnError {
    ConnError {
        reason: Reason::FlowControl,
        code: Code::Http2Protocol,
        detail,
    }
}

/// A budget of events that refills over time.
struct Budget {
    tokens: u32,
    burst: u32,
    per_sec: u32,
    last: Instant,
}

impl Budget {
    fn new(burst: u32, per_sec: u32) -> Self {
        Self {
            tokens: burst,
            burst,
            per_sec: per_sec.max(1),
            last: Instant::now(),
        }
    }

    /// Every token is there again: as good as a new one.
    fn full(&self) -> bool {
        let missing = u128::from(self.burst - self.tokens);
        self.last.elapsed().as_millis() * u128::from(self.per_sec) / 1000 >= missing
    }

    /// Takes one token; `false` when there is none left.
    fn take(&mut self) -> bool {
        if self.tokens < self.burst {
            let now = Instant::now();
            let earned =
                now.duration_since(self.last).as_millis() * u128::from(self.per_sec) / 1000;
            if earned > 0 {
                self.tokens = self.burst.min(
                    self.tokens
                        .saturating_add(earned.min(u128::from(u32::MAX)) as u32),
                );
                self.last = now;
            }
        } else {
            self.last = Instant::now();
        }
        if self.tokens == 0 {
            return false;
        }
        self.tokens -= 1;
        true
    }
}

/// How a request body goes to its handler.
enum Recv {
    /// Received in full before the handler runs: the request waits here,
    /// its body growing at the end of its buffer.
    Buffer(Request),
    /// Read by the handler as it arrives.
    Pipe {
        pipe: Rc<Pipe>,
        /// Received, not handed over yet.
        pending: Vec<u8>,
        limit: u64,
        /// Bytes the handler had taken at the last look.
        taken: u64,
        /// Against `Server::min_body_rate`, while it is on.
        clock: RateClock,
    },
    /// Nothing more to hand over: the body is complete, was refused, or has
    /// no reader any more. Late DATA is counted and dropped.
    Done,
}

/// What is left to send on a stream.
enum Send {
    /// The handler has not answered yet.
    Waiting,
    /// A body in memory, sent from `at`.
    Bytes { body: Body, at: usize },
    /// A body written as it is produced: the current piece, sent from `at`.
    Stream {
        body: StreamBody,
        piece: Piece,
        at: usize,
    },
    /// A file's range, read a piece at a time: the piece read last, sent
    /// from `at`, and the read in progress.
    File {
        file: FileBody,
        /// Where the next read starts, and how much of the range is left.
        next: u64,
        left: u64,
        piece: Vec<u8>,
        at: usize,
        reading: Option<FileRead>,
    },
    /// Only END_STREAM: an empty DATA frame, or a HEADERS frame with the
    /// trailer fields.
    End(Option<Trailers>),
    /// END_STREAM sent.
    Done,
}

impl Send {
    /// Whether what is left to send of the bytes in memory fits in one DATA
    /// frame: a short answer, or the last frame of one.
    fn short(&self) -> bool {
        match self {
            Send::Bytes { body, at } => body.as_bytes().len() - at <= DATA_FRAME,
            Send::Stream { piece, at, .. } => piece.len() - at <= DATA_FRAME,
            Send::File { .. } => false,
            Send::Waiting | Send::End(_) | Send::Done => true,
        }
    }
}

/// A read of a file body's next piece.
type FileRead = Pin<Box<dyn Future<Output = (std::io::Result<usize>, Vec<u8>)>>>;

/// The window that streams start with.
///
/// They start with `STREAM_WINDOW`, so that the body of an ordinary request
/// arrives without a round trip for more window; what bounds the bodies held
/// is then the connection's window, which comes back only while they stay
/// within the budget. Bodies that arrive side by side can use that window up
/// with none of them complete. The connection turns tight then: new SETTINGS
/// take the first window back from every stream, each gets more only as the
/// budget allows, and the connection's window comes back at once, so that the
/// oldest body always goes on.
///
/// One change waits for the client's acknowledgement before the next is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FirstWindow {
    /// `STREAM_WINDOW`.
    Open,
    /// Still that: the SETTINGS that take it away are not acknowledged yet.
    Closing,
    /// None: the connection is tight.
    Closed,
    /// `STREAM_WINDOW` again, with the SETTINGS that say so not acknowledged
    /// yet: until then the client's streams send less than they may.
    Opening,
}

impl FirstWindow {
    fn size(self) -> u32 {
        match self {
            FirstWindow::Closed => 0,
            _ => STREAM_WINDOW,
        }
    }

    fn acknowledged(self) -> bool {
        matches!(self, FirstWindow::Open | FirstWindow::Closed)
    }
}

struct Stream {
    id: u32,
    /// END_STREAM received.
    remote_done: bool,
    /// What the client may still send on this stream.
    recv_window: i64,
    /// Bytes received and dealt with, not granted back yet.
    unacked: u32,
    /// The window it is topped up to: `STREAM_WINDOW` or `WIDE_WINDOW`.
    full: u32,
    content_length: Option<u64>,
    /// The trailer fields that ended a body its handler reads as a stream,
    /// until they are handed over with the end of the body.
    trailers: Option<Box<Trailers>>,
    received: u64,
    /// Body bytes held for this stream: the buffered body (until the
    /// stream ends) or what its handler has not taken yet.
    held: u64,
    /// A body received in full before the handler runs, against the
    /// worker's budget for requests (`max_buffered_request_bytes`).
    charge: Charge,
    recv: Recv,
    send_window: i64,
    send: Send,
    head_only: bool,
    expect_continue: bool,
    continue_sent: bool,
    /// In the queue of streams with something to send.
    queued: bool,
    /// When the request (or the next piece of a streamed body) is due.
    deadline: Option<Instant>,
    /// Since when the stream has had data that flow control holds back.
    blocked_since: Option<Instant>,
}

impl Stream {
    /// Makes room for a wide window while the stream's body is `alone` on
    /// its connection, and takes back what of it has not been granted yet
    /// when it no longer is. A body received in full first says that it is
    /// that long. One its handler reads as a stream shows that the handler
    /// takes it as it comes: a handler that takes nothing holds no more than
    /// `STREAM_WINDOW`.
    fn widen(&mut self, alone: bool) {
        let wide = alone
            && match &self.recv {
                Recv::Buffer(_) => self
                    .content_length
                    .is_some_and(|len| len > u64::from(STREAM_WINDOW)),
                Recv::Pipe { taken, .. } => *taken >= u64::from(STREAM_WINDOW),
                Recv::Done => false,
            };
        if wide {
            self.unacked += WIDE_WINDOW - self.full;
            self.full = WIDE_WINDOW;
        } else {
            let back = (self.full - STREAM_WINDOW).min(self.unacked);
            self.unacked -= back;
            self.full -= back;
        }
    }

    /// Data to send and a window to send it in (or only the end).
    fn sendable(&self) -> bool {
        match &self.send {
            Send::Bytes { body, at } => *at < body.len() && self.send_window > 0,
            Send::Stream { piece, at, .. } => *at < piece.len() && self.send_window > 0,
            Send::File { piece, at, .. } => *at < piece.len() && self.send_window > 0,
            Send::End(_) => true,
            Send::Waiting | Send::Done => false,
        }
    }

    fn has_data(&self) -> bool {
        match &self.send {
            Send::Bytes { body, at } => *at < body.len(),
            Send::Stream { piece, at, .. } => *at < piece.len(),
            Send::File { piece, at, .. } => *at < piece.len(),
            _ => false,
        }
    }

    /// Bytes of the response held in memory and not sent yet: what counts
    /// against the connection's budget for responses. A `&'static` body
    /// costs nothing. A shared piece counts in full, since nothing says who
    /// else holds it.
    fn unsent(&self) -> u64 {
        match &self.send {
            Send::Bytes {
                body: Body::Owned(bytes),
                at,
            } => (bytes.len() - *at) as u64,
            Send::Stream { piece, at, .. } => (piece.len() - *at) as u64,
            // A file's piece is taken out while the next one is read.
            Send::File { piece, at, .. } => piece.len().saturating_sub(*at) as u64,
            _ => 0,
        }
    }
}

/// What a header block is for.
#[derive(Clone, Copy)]
enum Purpose {
    /// Opens a stream. `refuse` says to reset it at once (self-dependency).
    Open { refuse: bool },
    /// Trailers of the stream in that slot.
    Trailers(usize),
    /// A HEADERS frame where none may come: answer after decoding.
    Misplaced(usize),
    /// Decode for the table's sake only.
    Ignore,
}

/// A header block spread over HEADERS and CONTINUATION frames.
struct Block {
    stream: u32,
    end_stream: bool,
    purpose: Purpose,
    fragment: Vec<u8>,
    deadline: Instant,
}

/// What a parked HTTP/2 connection keeps of its [`Session`] (see
/// `crate::park`), as bytes: no stream is open, nothing waits to be sent, and
/// the rest is as in a new session.
pub(crate) struct Rested(pub(crate) Record<Vec<u8>>);

/// A connection that parks: its place in the `Parking` of its accept loop,
/// which its socket's receive now wakes, and what it keeps.
pub(crate) type Parks = (Reserved, Rested);

/// What the loop must do for the handlers.
pub(crate) enum Event {
    /// Drop the handler of this slot: its stream is gone.
    Stop(usize),
}

/// The protocol state of one connection.
pub(crate) struct Session<'a> {
    cfg: &'a Config,
    peer: Option<SocketAddr>,
    decoder: Decoder,
    encoder: Encoder,
    /// The client's `SETTINGS_INITIAL_WINDOW_SIZE` and `MAX_FRAME_SIZE`.
    peer_window: i64,
    peer_frame: usize,
    conn_send: i64,
    /// The client closed its side: it can send no more window, so a
    /// response its flow control holds back can never go out.
    peer_closed: bool,
    conn_recv: i64,
    conn_unacked: u32,
    /// Body bytes the streams hold, at most `budget`.
    held: u64,
    /// How many bytes of bodies the streams may hold, and how many of
    /// responses.
    budget: u64,
    first_window: FirstWindow,
    /// The client has acknowledged our first SETTINGS.
    settings_acked: bool,
    /// Response bytes the streams hold, not sent yet, and how many they may
    /// before handlers wait. Bytes copied into the output count until the
    /// write that sends them is done.
    unsent: u64,
    /// Of `unsent`, the bytes in `out`.
    out_unsent: u64,
    /// Requests whose handlers are due to start, in order.
    starts: VecDeque<(usize, Request)>,
    /// Window may be due: data was dealt with, or the budget freed.
    grant_due: bool,
    streams: Vec<Option<Stream>>,
    free: Vec<usize>,
    /// `(id, slot)` of the open streams, by id.
    ids: Vec<(u32, usize)>,
    /// The highest stream id the client has used.
    last_id: u32,
    /// Recently closed streams, and whether we reset them.
    closed: VecDeque<(u32, bool)>,
    block: Option<Block>,
    /// Frames to send.
    pub(crate) out: Vec<u8>,
    /// A producer's piece of a streamed body was taken since the last look:
    /// the producer runs next, and may have another one ready.
    fed: bool,
    /// As `gather` in the HTTP/1.1 server's `write_stream`.
    gather: u8,
    queue: VecDeque<usize>,
    settings_seen: bool,
    /// The last stream id of the GOAWAY we sent.
    goaway: Option<u32>,
    /// The client was asked to open another connection (see
    /// [`ask_to_leave`](Self::ask_to_leave)).
    leaving: bool,
    failed: bool,
    resets: Budget,
    cheap: Budget,
    /// WINDOW_UPDATE frames that may still arrive with nothing left to send
    /// before they count as frames that do no work:
    /// `WINDOW_UPDATES_PER_DATA` for each DATA frame sent, less those that
    /// came (see `late_window_update`).
    window_credit: u32,
    events: Vec<Event>,
    pub(crate) wakers: Wakers,
    /// Since when no stream has been open.
    idle_since: Instant,
    /// When the client must have acknowledged our SETTINGS by. Once it has
    /// closed its side it can acknowledge nothing: then when to see whether
    /// it is still there (see [`probe_after`](Self::probe_after)).
    look_at: Instant,
    /// Requests have followed one another within `KEEP_STREAMS`: the memory
    /// for streams is kept between them, and given back once the connection
    /// has been idle for that long.
    warm: bool,
    /// The memory for streams has been given back at least once.
    released: bool,
    /// The queue of handlers to start (`starts`) has been given back once
    /// after a burst of streams, since the memory for streams last was.
    starts_shrunk: bool,
    /// It grew past four again after that: bursts keep coming, and it is
    /// kept until the memory for streams is given back.
    keep_starts: bool,
    /// The last park was a short one (see `BACK_SOON`).
    patient: bool,
    /// A buffer reused for lowercased response header names, and for the
    /// fields of a request header block while it is decoded.
    name: Vec<u8>,
}

impl<'a> Session<'a> {
    pub(crate) fn new(cfg: &'a Config, peer: Option<SocketAddr>) -> Self {
        // Streams cancelled before their answer, a second: what
        // `Server::max_stream_resets` says, or as many as may be open.
        let resets = match cfg.max_stream_resets {
            0 => cfg.max_concurrent_streams.max(50),
            set => set,
        };
        Self {
            cfg,
            peer,
            decoder: Decoder::new(TABLE_SIZE),
            encoder: Encoder::new(),
            peer_window: i64::from(frame::DEFAULT_WINDOW),
            peer_frame: frame::DEFAULT_FRAME_SIZE,
            conn_send: i64::from(frame::DEFAULT_WINDOW),
            peer_closed: false,
            conn_recv: i64::from(CONN_WINDOW),
            conn_unacked: 0,
            held: 0,
            budget: budget(cfg),
            first_window: FirstWindow::Open,
            settings_acked: false,
            unsent: 0,
            out_unsent: 0,
            starts: VecDeque::new(),
            grant_due: false,
            streams: Vec::new(),
            free: Vec::new(),
            ids: Vec::new(),
            last_id: 0,
            closed: VecDeque::new(),
            block: None,
            out: Vec::new(),
            fed: false,
            gather: GATHER_ROUNDS + 1,
            queue: VecDeque::new(),
            settings_seen: false,
            goaway: None,
            leaving: false,
            failed: false,
            resets: Budget::new(resets.saturating_mul(2), resets),
            cheap: Budget::new(CHEAP_BURST, CHEAP_PER_SEC),
            window_credit: 0,
            events: Vec::new(),
            wakers: Wakers::default(),
            idle_since: Instant::now(),
            look_at: Instant::now() + SETTINGS_ACK_TIMEOUT,
            warm: false,
            released: false,
            starts_shrunk: false,
            keep_starts: false,
            patient: false,
            name: Vec::new(),
        }
    }

    /// In a [`Rested`], with the client's frame size (at most 2^24 - 1): the
    /// connection is tight.
    const RESTS_TIGHT: u32 = 1 << 31;

    /// The session of a connection that parked, as it was. `bytes`: those of
    /// its [`Rested`]. `epoch`: as given to [`rest`](Self::rest).
    fn resumed(cfg: &'a Config, peer: Option<SocketAddr>, epoch: Instant, bytes: Vec<u8>) -> Self {
        fn take<const N: usize>(from: &mut &[u8]) -> [u8; N] {
            let (taken, rest) = from.split_at(N);
            *from = rest;
            taken.try_into().expect("as many bytes as asked for")
        }
        let from = &mut &bytes[..];
        let mut int = || i32::from_le_bytes(take(from));
        let (peer_window, conn_send, conn_recv) = (int(), int(), int());
        let mut number = || u32::from_le_bytes(take(from));
        let (peer_frame, conn_unacked) = (number(), number());
        let (last_id, window_credit) = (number(), number());
        let first_window = match peer_frame & Self::RESTS_TIGHT {
            0 => FirstWindow::Open,
            _ => FirstWindow::Closed,
        };
        let mut time = || epoch + Duration::from_nanos(u64::from_le_bytes(take(from)));
        let (idle_since, parked_at) = (time(), time());
        let session = Self {
            decoder: Decoder::load(from, TABLE_SIZE),
            encoder: Encoder::load(from),
            // What is left: the closed streams.
            closed: from
                .chunks_exact(4)
                .map(|id| (u32::from_le_bytes([id[0], id[1], id[2], id[3]]), true))
                .collect(),
            peer_window: i64::from(peer_window),
            peer_frame: (peer_frame & !Self::RESTS_TIGHT) as usize,
            conn_send: i64::from(conn_send),
            conn_recv: i64::from(conn_recv),
            conn_unacked,
            first_window,
            settings_acked: true,
            settings_seen: true,
            last_id,
            window_credit,
            idle_since,
            released: true,
            patient: parked_at.elapsed() < cfg.park_after.saturating_mul(BACK_SOON),
            ..Self::new(cfg, peer)
        };
        give_buffer(bytes);
        session
    }

    /// What the connection parks with; `None` if there is more to its session
    /// than a [`Rested`] keeps: a stream, a frame to send, a limit partly
    /// used. `epoch`: a time before the connection was there.
    ///
    /// Not looked at: `queue`, which with no stream open names only closed
    /// ones, that [`fill`](Self::fill) would skip.
    fn rest(&self, epoch: Instant) -> Option<Rested> {
        let quiet = self.settings_seen
            && self.settings_acked
            && self.first_window.acknowledged()
            && self.ids.is_empty()
            && self.out.is_empty()
            && self.block.is_none()
            && self.starts.is_empty()
            && self.events.is_empty()
            && self.held == 0
            && self.unsent == 0
            && !self.grant_due
            && !self.peer_closed
            && self.goaway.is_none()
            && !self.leaving
            && !self.failed
            && self.resets.full()
            && self.cheap.full();
        if !quiet {
            return None;
        }
        // Windows are at most 2^31 - 1, and with no stream open none is
        // below zero.
        let window = |n: i64| i32::try_from(n).ok();
        let windows = [
            window(self.peer_window)?,
            window(self.conn_send)?,
            window(self.conn_recv)?,
        ];
        let tight = if self.tight() { Self::RESTS_TIGHT } else { 0 };
        let numbers = [
            u32::try_from(self.peer_frame).ok()? | tight,
            self.conn_unacked,
            self.last_id,
            self.window_credit,
        ];
        let times = [self.idle_since, Instant::now()]
            .map(|at| at.saturating_duration_since(epoch).as_nanos() as u64);
        let mut out = take_buffer();
        out.extend(windows.iter().flat_map(|n| n.to_le_bytes()));
        out.extend(numbers.iter().flat_map(|n| n.to_le_bytes()));
        out.extend(times.iter().flat_map(|n| n.to_le_bytes()));
        self.decoder.save(&mut out);
        self.encoder.save(&mut out);
        // Of the streams closed last, those we reset, whose late frames are
        // ignored. One on a stream the client ended is answered as on any
        // stream closed longer ago.
        let ours = self.closed.iter().filter(|&&(_, by_us)| by_us);
        out.extend(ours.flat_map(|(id, _)| id.to_le_bytes()));
        // Two header tables of 4 KiB at most, and so never too long.
        Record::new(out).map(Rested)
    }

    /// Our SETTINGS, and the connection window we grant beyond the default.
    pub(crate) fn start(&mut self) {
        self.reserve_out();
        frame::write_settings(
            &mut self.out,
            &[
                (
                    frame::MAX_CONCURRENT_STREAMS,
                    self.cfg.max_concurrent_streams,
                ),
                (
                    frame::MAX_HEADER_LIST_SIZE,
                    u32::try_from(self.cfg.max_head_size).unwrap_or(u32::MAX),
                ),
                (frame::INITIAL_WINDOW_SIZE, STREAM_WINDOW),
                // Streams are sent in turn; priority signals are ignored.
                (frame::NO_RFC7540_PRIORITIES, 1),
            ],
        );
        frame::write_window_update(&mut self.out, 0, CONN_WINDOW - frame::DEFAULT_WINDOW);
    }

    fn reserve_out(&mut self) {
        if self.out.capacity() == 0 {
            self.out = take_buffer();
        }
    }

    /// The next handler to drop, in no particular order.
    pub(crate) fn pop_event(&mut self) -> Option<Event> {
        self.events.pop()
    }

    /// Handlers wait: the connection holds as many response bytes as it
    /// may, and the client has not taken them yet.
    pub(crate) fn handlers_wait(&self) -> bool {
        self.unsent >= self.budget
    }

    /// Requests whose handlers have not started yet.
    pub(crate) fn starts_waiting(&self) -> bool {
        !self.starts.is_empty()
    }

    /// The next request whose handler may start, unless handlers wait.
    /// Queues the handler of the stream in `slot` to start. The queue's
    /// first allocation holds one request: Rust's would hold four (672
    /// bytes), kept with the stream memory while the connection is warm, and
    /// most connections have one request at a time. A queue grown past four
    /// is given back the first time it is empty, and kept from the second
    /// on (see `next_start`).
    fn push_start(&mut self, slot: usize, req: Request) {
        if self.starts.capacity() == 0 {
            self.starts.reserve_exact(1);
        }
        self.starts.push_back((slot, req));
    }

    pub(crate) fn next_start(&mut self) -> Option<(usize, Request)> {
        if self.handlers_wait() {
            return None;
        }
        let next = self.starts.pop_front();
        if next.is_none() && self.starts.capacity() > 4 && !self.keep_starts {
            // A burst of streams opened together grew the queue. Its
            // requests are large (168 bytes each): after one burst, as when a
            // client opens several long requests at once, the memory would
            // stay with the connection for as long as they last, so it is
            // given back. When bursts keep coming, as from a client with many
            // streams in flight, giving it back each time cost up to 4.5%
            // more instructions per request: from the second burst on it is
            // kept, until the connection is idle (`release_streams`).
            if self.starts_shrunk {
                self.keep_starts = true;
            } else {
                self.starts = VecDeque::new();
                self.starts_shrunk = true;
            }
        }
        next
    }

    /// The handler of the stream in `slot` panicked: the stream is
    /// answered with `500`, or reset if its answer had begun. The
    /// connection goes on.
    pub(crate) fn handler_panicked(&mut self, slot: usize) {
        let Some(st) = self.stream(slot) else {
            return;
        };
        if matches!(st.send, Send::Waiting) {
            let _ = self.answer_status(slot, 500);
        } else {
            let _ = self.reset(slot, Reason::Internal);
        }
    }

    /// No more frames will be read: an error, or a GOAWAY with every
    /// stream finished.
    pub(crate) fn finished(&self) -> bool {
        self.failed || (self.goaway.is_some() && self.ids.is_empty() && self.block.is_none())
    }

    pub(crate) fn failed(&self) -> bool {
        self.failed
    }

    /// Too much output waits: stop reading.
    pub(crate) fn paused(&self) -> bool {
        self.out.len() >= OUT_PAUSE
    }

    /// Whether the next write waits a turn of the worker for producers of
    /// streamed bodies that have had a piece ready each time (see
    /// `GATHER_ROUNDS`). Asked once a pass of the connection; `writing` says
    /// that a write is in flight.
    pub(crate) fn gathers(&mut self, writing: bool) -> bool {
        const FULL: u8 = GATHER_ROUNDS + 1;
        if writing {
            if self.fed {
                // Pieces come faster than they are written. `fed` stays: the
                // write may end before the producer has run again.
                self.gather = FULL;
            }
            return false;
        }
        let fed = mem::take(&mut self.fed);
        if self.out.is_empty() {
            return false;
        }
        // With the last stream closed nothing more comes, and the connection
        // may be about to end.
        let waits = !self.failed && !self.ids.is_empty();
        if fed && waits && self.gather > 1 && self.out.len() < OUT_HIGH {
            self.gather -= 1;
            return true;
        }
        // The write goes out now. If it has waited and nothing came, the
        // next one does not wait.
        let in_vain = !fed && self.gather < FULL;
        self.gather = if self.gather == 0 || in_vain { 0 } else { FULL };
        false
    }

    /// Takes the output to write, and the bytes of it that count against
    /// the budget for responses until [`wrote`](Self::wrote) is called.
    pub(crate) fn take_out(&mut self) -> (Vec<u8>, u64) {
        let out = mem::take(&mut self.out);
        (out, mem::take(&mut self.out_unsent))
    }

    /// A write taken with [`take_out`](Self::take_out) is done.
    pub(crate) fn wrote(&mut self, counted: u64) {
        self.unsent -= counted;
    }

    pub(crate) fn open_streams(&self) -> usize {
        self.ids.len()
    }

    // ------------------------------------------------------------ input

    /// Handles every complete frame at the start of `input`; returns how
    /// many bytes that was. A connection error is answered here (GOAWAY)
    /// and ends the reading.
    pub(crate) fn receive<H: Handler>(&mut self, input: &[u8], handler: &H) -> usize {
        let mut at = 0;
        while !self.failed && !self.paused() {
            let Some(head) = input.get(at..at + frame::HEAD_LEN) else {
                break;
            };
            let head = Head::parse(head);
            if head.len > MAX_FRAME {
                self.fail(frame_size("a frame larger than SETTINGS_MAX_FRAME_SIZE"));
                break;
            }
            let end = at + frame::HEAD_LEN + head.len;
            let Some(payload) = input.get(at + frame::HEAD_LEN..end) else {
                break;
            };
            at = end;
            if let Err(e) = self.frame(head, payload, handler) {
                self.fail(e);
            }
        }
        self.reserve_out();
        self.grant();
        at
    }

    /// Ends the connection with a GOAWAY saying why.
    pub(crate) fn fail(&mut self, e: ConnError) {
        if self.failed {
            return;
        }
        self.failed = true;
        let debug = format!("{}: {}", e.code, e.detail);
        self.reserve_out();
        frame::write_goaway(&mut self.out, self.last_id, e.reason, debug.as_bytes());
        let slots: Vec<usize> = self.ids.iter().map(|&(_, slot)| slot).collect();
        for slot in slots {
            self.remove(slot, Failure::Cut, false);
        }
        self.block = None;
        self.queue.clear();
    }

    /// The client closed its side of the connection: no frame comes any
    /// more. Streams still waiting for their request are dropped; the
    /// others are answered, then the connection ends. An answer that
    /// flow control holds back is reset as soon as it is (see
    /// `blocked_limit`).
    pub(crate) fn on_eof(&mut self) {
        self.peer_closed = true;
        self.go_away();
        self.block = None;
        let waiting: Vec<usize> = self
            .ids
            .iter()
            .map(|&(_, slot)| slot)
            .filter(|&slot| {
                self.streams[slot]
                    .as_ref()
                    .is_some_and(|st| !st.remote_done)
            })
            .collect();
        for slot in waiting {
            self.remove(slot, Failure::Cut, true);
        }
        self.look_at = Instant::now() + self.probe_after();
    }

    /// How long after the client closed its side, and then how often, a PING
    /// is sent while a response is not over. A client that still reads is
    /// free to ignore it. From one that is gone it brings a reset, which
    /// fails the write after it: a response with nothing to send (a quiet
    /// event stream) would otherwise keep the connection for ever.
    fn probe_after(&self) -> Duration {
        self.cfg.write_timeout.max(Duration::from_millis(100))
    }

    /// Asks the client to send its next requests on another connection,
    /// without refusing one that is on its way (RFC 9113, section 6.8): a
    /// GOAWAY that takes every stream. The client closes the connection once
    /// its requests are answered. If it does not, the last GOAWAY follows
    /// ([`go_away`](Self::go_away)) after `idle_timeout`, as on any other:
    /// closed earlier, the connection could still hold the end of an answer
    /// for a client on a slow link, which would lose it.
    pub(crate) fn ask_to_leave(&mut self) {
        self.leaving = true;
        // Ahead of the answers that wait to be sent. A client that sees the
        // end of an answer first sends its next request on this connection,
        // and some then fail it (Node's `http2` does). What waits begins with
        // a whole frame: `take_out` takes all there is.
        let mut goaway = Vec::with_capacity(frame::HEAD_LEN + 8);
        frame::write_goaway(&mut goaway, u32::MAX, Reason::NoError, b"");
        self.reserve_out();
        drop(self.out.splice(0..0, goaway));
    }

    /// Whether the client can be asked to leave: it was not, and the
    /// connection does not end anyway. Nor before it has acknowledged the
    /// server's SETTINGS, which must be the first frame it gets.
    pub(crate) fn can_leave(&self) -> bool {
        self.settings_acked && !self.leaving && self.goaway.is_none() && !self.failed
    }

    /// Stops taking new streams: GOAWAY with the last one taken. The
    /// connection ends once the open streams are finished.
    pub(crate) fn go_away(&mut self) {
        if self.goaway.is_some() || self.failed {
            return;
        }
        self.goaway = Some(self.last_id);
        self.reserve_out();
        frame::write_goaway(&mut self.out, self.last_id, Reason::NoError, b"");
    }

    fn frame<H: Handler>(
        &mut self,
        head: Head,
        payload: &[u8],
        handler: &H,
    ) -> Result<(), ConnError> {
        if let Some(block) = &self.block {
            if head.kind != frame::CONTINUATION || head.stream != block.stream {
                return Err(protocol("a header block was interrupted by another frame"));
            }
        }
        if !self.settings_seen && (head.kind != frame::SETTINGS || head.has(frame::ACK)) {
            return Err(protocol("the client's first frame was not SETTINGS"));
        }
        match head.kind {
            frame::DATA => self.on_data(head, payload),
            frame::HEADERS => self.on_headers(head, payload, handler),
            frame::PRIORITY => self.on_priority(head, payload),
            frame::RST_STREAM => self.on_rst(head, payload),
            frame::SETTINGS => self.on_settings(head, payload),
            frame::PUSH_PROMISE => Err(protocol("a client sent PUSH_PROMISE")),
            frame::PING => self.on_ping(head, payload),
            frame::GOAWAY => self.on_goaway(head),
            frame::WINDOW_UPDATE => self.on_window_update(head, payload),
            frame::CONTINUATION => self.on_continuation(head, payload, handler),
            // Unknown types are ignored (RFC 9113, section 5.5).
            _ => self.cheap(),
        }
    }

    fn cheap(&mut self) -> Result<(), ConnError> {
        if self.cheap.take() {
            Ok(())
        } else {
            Err(ConnError {
                reason: Reason::EnhanceYourCalm,
                code: Code::Http2Flood,
                detail: "too many frames that do no work (PING, SETTINGS, PRIORITY, empty \
                         DATA or CONTINUATION, WINDOW_UPDATE with nothing to send, frames \
                         for closed streams, unknown types)",
            })
        }
    }

    fn reset_budget(&mut self) -> Result<(), ConnError> {
        if self.resets.take() {
            Ok(())
        } else {
            Err(ConnError {
                reason: Reason::EnhanceYourCalm,
                code: Code::Http2TooManyResets,
                detail: "too many streams cancelled or refused in a short time",
            })
        }
    }

    fn slot_of(&self, id: u32) -> Option<usize> {
        self.ids
            .binary_search_by_key(&id, |&(id, _)| id)
            .ok()
            .map(|i| self.ids[i].1)
    }

    fn stream(&mut self, slot: usize) -> Option<&mut Stream> {
        self.streams.get_mut(slot).and_then(Option::as_mut)
    }

    /// `Some(by_us)` for a stream closed recently.
    fn closed_by_us(&self, id: u32) -> Option<bool> {
        self.closed
            .iter()
            .rev()
            .find(|&&(closed, _)| closed == id)
            .map(|&(_, by_us)| by_us)
    }

    fn on_data(&mut self, head: Head, payload: &[u8]) -> Result<(), ConnError> {
        let min_rate = self.cfg.min_body_rate;
        if head.stream == 0 {
            return Err(protocol("DATA on stream 0"));
        }
        frame::unpad(&head, payload).map_err(|()| protocol("DATA with more padding than data"))?;
        // Flow control counts the whole payload, padding included.
        let len = payload.len();
        if len as i64 > self.conn_recv {
            return Err(flow_control(
                "DATA past the connection's flow-control window",
            ));
        }
        self.conn_recv -= len as i64;
        self.conn_unacked += len as u32;
        let data = frame::unpadded(&head, payload);
        let end = head.has(frame::END_STREAM);
        let Some(slot) = self.slot_of(head.stream) else {
            if head.stream > self.last_id {
                return Err(protocol("DATA on a stream that was never opened"));
            }
            if self.closed_by_us(head.stream) != Some(true) {
                self.reset_closed(head.stream, Reason::StreamClosed)?;
            }
            return Ok(());
        };
        let limit = self.cfg.max_body_size as u64;
        let buffered_limit = self.cfg.buffered_limit();
        let Some(st) = self.stream(slot) else {
            return Ok(());
        };
        if st.remote_done {
            return self.reset(slot, Reason::StreamClosed);
        }
        if len as i64 > st.recv_window {
            return self.reset(slot, Reason::FlowControl);
        }
        st.recv_window -= len as i64;
        // Padding is granted back at once; the data when it is dealt with.
        st.unacked += (len - data.len()) as u32;
        st.received += data.len() as u64;
        if st.content_length.is_some_and(|cl| st.received > cl) {
            return self.reset(slot, Reason::Protocol);
        }
        if data.is_empty() && !end {
            self.cheap()?;
        }
        let Some(st) = self.stream(slot) else {
            return Ok(());
        };
        let over = match &st.recv {
            Recv::Buffer(_) => (st.received > limit).then_some(None),
            Recv::Pipe { limit, .. } => (st.received > *limit).then_some(Some(*limit)),
            Recv::Done => None,
        };
        match over {
            Some(None) => {
                // Too large to hold: answer now, without the handler.
                st.recv = Recv::Done;
                st.unacked += data.len() as u32;
                self.drop_held(slot);
                return self.answer_status(slot, 413);
            }
            Some(Some(limit)) => {
                st.unacked += data.len() as u32;
                self.end_pipe(slot, Err(Failure::TooLarge(limit)));
                return Ok(());
            }
            None => {}
        }
        if matches!(&st.recv, Recv::Buffer(req) if req.buf.capacity() - req.buf.len() < data.len())
        {
            self.make_room(slot, data.len());
        }
        let Some(st) = self.stream(slot) else {
            return Ok(());
        };
        match &mut st.recv {
            Recv::Buffer(req) => {
                let charged = st.charge.bytes() + data.len() as u64;
                if !st.charge.grow_to(charged, buffered_limit) {
                    // The worker holds as many request bytes as it may.
                    st.recv = Recv::Done;
                    st.unacked += data.len() as u32;
                    budget::note_refused(buffered_limit);
                    self.refuse(slot);
                    return Ok(());
                }
                if let Some(buf) = Rc::get_mut(&mut req.buf) {
                    buf.extend_from_slice(data);
                }
                st.unacked += data.len() as u32;
                st.held += data.len() as u64;
                self.held += data.len() as u64;
            }
            Recv::Pipe { pending, clock, .. } => {
                pending.extend_from_slice(data);
                st.held += data.len() as u64;
                // A piece arrived: the timeout for the next one starts when
                // the handler waits for it again (`service`), not from the
                // first wait, so a body that keeps coming has no deadline as
                // a whole.
                if !data.is_empty() {
                    st.deadline = None;
                    if min_rate.is_on() {
                        clock.got(data.len(), Instant::now());
                    }
                }
                self.held += data.len() as u64;
            }
            Recv::Done => st.unacked += data.len() as u32,
        }
        if end {
            self.remote_end(slot)?;
        } else {
            self.service(slot);
        }
        Ok(())
    }

    /// END_STREAM arrived on the stream in `slot`.
    fn remote_end(&mut self, slot: usize) -> Result<(), ConnError> {
        let Some(st) = self.stream(slot) else {
            return Ok(());
        };
        st.remote_done = true;
        st.deadline = None;
        if st.content_length.is_some_and(|cl| cl != st.received) {
            return self.reset(slot, Reason::Protocol);
        }
        match mem::replace(&mut st.recv, Recv::Done) {
            Recv::Buffer(mut req) => {
                let start = req.head.len;
                req.body = BodyBytes::InBuffer(start..req.buf.len());
                self.push_start(slot, req);
            }
            pipe @ Recv::Pipe { .. } => {
                st.recv = pipe;
                self.service(slot);
            }
            Recv::Done => {}
        }
        self.close_if_done(slot);
        Ok(())
    }

    /// Makes room for more of a body that is received whole, of which `len`
    /// bytes are here: for as much of the rest it announced as it has sent so
    /// far, at least 1 MiB, so that it is not copied while it grows. Within
    /// [`ROOM_AHEAD`] for the connection; past that the buffer grows as any
    /// `Vec` does.
    #[cold]
    fn make_room(&mut self, slot: usize, len: usize) {
        let free = |st: &Stream| match &st.recv {
            Recv::Buffer(req) => req.buf.capacity() - req.buf.len(),
            _ => 0,
        };
        let ahead: usize = self.streams.iter().flatten().map(free).sum();
        let Some(st) = self.stream(slot) else {
            return;
        };
        let left = st.content_length.map_or(0, |all| all - st.received);
        let Recv::Buffer(req) = &mut st.recv else {
            return;
        };
        let more = left.min((req.buf.len() as u64).max(1 << 20)) as usize;
        if let Some(buf) = Rc::get_mut(&mut req.buf) {
            if ahead + more <= ROOM_AHEAD {
                buf.reserve_exact(len + more);
            }
        }
    }

    fn on_headers<H: Handler>(
        &mut self,
        head: Head,
        payload: &[u8],
        handler: &H,
    ) -> Result<(), ConnError> {
        let id = head.stream;
        if id == 0 {
            return Err(protocol("HEADERS on stream 0"));
        }
        if id % 2 == 0 {
            return Err(protocol("HEADERS on an even-numbered stream"));
        }
        frame::unpad(&head, payload)
            .map_err(|()| protocol("HEADERS with more padding than data"))?;
        let mut fragment = frame::unpadded(&head, payload);
        let mut self_dependent = false;
        if head.has(frame::PRIORITY_FLAG) {
            if fragment.len() < 5 {
                return Err(frame_size("HEADERS too short for its priority fields"));
            }
            self_dependent = frame::dependency(fragment) == id;
            fragment = &fragment[5..];
        }
        let purpose = match self.slot_of(id) {
            Some(slot) => {
                let remote_done = self.stream(slot).is_some_and(|st| st.remote_done);
                if remote_done || self_dependent {
                    Purpose::Misplaced(slot)
                } else {
                    Purpose::Trailers(slot)
                }
            }
            None if id > self.last_id => {
                self.last_id = id;
                if self.goaway.is_some() {
                    Purpose::Ignore
                } else {
                    Purpose::Open {
                        refuse: self_dependent,
                    }
                }
            }
            None => match self.closed_by_us(id) {
                Some(true) => Purpose::Ignore,
                Some(false) => {
                    return Err(ConnError {
                        reason: Reason::StreamClosed,
                        code: Code::Http2Protocol,
                        detail: "HEADERS on a closed stream",
                    })
                }
                None => return Err(protocol("a stream identifier lower than one used before")),
            },
        };
        let end_stream = head.has(frame::END_STREAM);
        if head.has(frame::END_HEADERS) {
            return self.header_block(id, end_stream, purpose, fragment, handler);
        }
        if fragment.is_empty() {
            self.cheap()?;
        }
        self.check_block_size(fragment.len())?;
        self.block = Some(Block {
            stream: id,
            end_stream,
            purpose,
            fragment: fragment.to_vec(),
            deadline: Instant::now() + self.cfg.request_timeout,
        });
        Ok(())
    }

    fn check_block_size(&self, len: usize) -> Result<(), ConnError> {
        if len > self.cfg.max_head_size.max(16 * 1024) {
            return Err(ConnError {
                reason: Reason::EnhanceYourCalm,
                code: Code::Http2HeadersTooLarge,
                detail: "a header block larger than the server's max_head_size",
            });
        }
        Ok(())
    }

    fn on_continuation<H: Handler>(
        &mut self,
        head: Head,
        payload: &[u8],
        handler: &H,
    ) -> Result<(), ConnError> {
        let Some(block) = &mut self.block else {
            return Err(protocol("CONTINUATION without a header block to continue"));
        };
        block.fragment.extend_from_slice(payload);
        let len = block.fragment.len();
        if !head.has(frame::END_HEADERS) {
            if payload.is_empty() {
                self.cheap()?;
            }
            return self.check_block_size(len);
        }
        let block = self.block.take().expect("a header block");
        self.check_block_size(len)?;
        self.header_block(
            block.stream,
            block.end_stream,
            block.purpose,
            &block.fragment,
            handler,
        )
    }

    /// A complete header block.
    fn header_block<H: Handler>(
        &mut self,
        id: u32,
        end_stream: bool,
        purpose: Purpose,
        fragment: &[u8],
        handler: &H,
    ) -> Result<(), ConnError> {
        let compression = |_| ConnError {
            reason: Reason::Compression,
            code: Code::Http2Protocol,
            detail: "a header block HPACK cannot decode",
        };
        match purpose {
            Purpose::Ignore => {
                self.decoder
                    .decode(fragment, |_, _| {})
                    .map_err(compression)?;
                self.cheap()
            }
            Purpose::Misplaced(slot) => {
                self.decoder
                    .decode(fragment, |_, _| {})
                    .map_err(compression)?;
                let reason = if self.stream(slot).is_some_and(|st| st.remote_done) {
                    Reason::StreamClosed
                } else {
                    Reason::Protocol
                };
                self.reset(slot, reason)
            }
            Purpose::Trailers(slot) => {
                // Kept only where a handler reads the body as a stream.
                let keep = self
                    .stream(slot)
                    .is_some_and(|st| matches!(st.recv, Recv::Pipe { .. }));
                let mut trailers = TrailerBlock::new(self.cfg.max_head_size, keep);
                self.decoder
                    .decode(fragment, |n, v| trailers.field(n, v))
                    .map_err(compression)?;
                if trailers.error.is_some() || !end_stream {
                    return self.reset(slot, Reason::Protocol);
                }
                if keep {
                    if let Some(st) = self.stream(slot) {
                        st.trailers = Some(Box::new(trailers.fields));
                    }
                }
                self.remote_end(slot)
            }
            Purpose::Open { refuse } => {
                let mut builder =
                    Builder::with_scratch(self.cfg.max_head_size, mem::take(&mut self.name));
                let decoded = self.decoder.decode(fragment, |n, v| builder.field(n, v));
                let built = builder.finish(self.peer);
                self.name = builder.into_scratch();
                decoded.map_err(compression)?;
                if refuse {
                    return self.reset_closed(id, Reason::Protocol);
                }
                if self.ids.len() >= self.cfg.max_concurrent_streams as usize {
                    return self.refuse_new(id);
                }
                match built {
                    Built::Malformed(_) => self.reset_closed(id, Reason::Protocol),
                    Built::Status(status) => {
                        let slot = self.open(id, end_stream, None, false);
                        self.answer_status(slot, status)
                    }
                    Built::Request(mut req) => {
                        let delay = self.cfg.max_queue_delay_us;
                        if crate::memlimit::refusing(self.cfg.memory_exempt)
                            || (delay != 0 && !crate::overload::admit())
                        {
                            drop(req);
                            self.refuse_overloaded(id);
                            return Ok(());
                        }
                        // The head counts against the worker's budget for
                        // requests, past its first 4 KiB as over HTTP/1.1,
                        // until the request is dropped: HPACK lets a client
                        // name a field of 4 KiB with one byte, so that 100
                        // streams of `max_head_size` each cost it a few
                        // kilobytes on the wire, on every connection.
                        let counted = req.head.len.saturating_sub(budget::FREE) as u64;
                        if counted > 0 {
                            let limit = self.cfg.buffered_limit();
                            if !req.charge.grow_to(counted, limit) {
                                budget::note_refused(limit);
                                drop(req);
                                self.refuse_overloaded(id);
                                return Ok(());
                            }
                        }
                        self.open_request(id, end_stream, req, handler);
                        Ok(())
                    }
                }
            }
        }
    }

    /// Adds a stream.
    fn open(
        &mut self,
        id: u32,
        end_stream: bool,
        content_length: Option<u64>,
        head_only: bool,
    ) -> usize {
        if self.tight() {
            self.loosen();
        }
        let initial = self.first_window.size();
        let stream = Stream {
            id,
            remote_done: end_stream,
            recv_window: i64::from(initial),
            // A stream with a body is owed the rest of a full window, which
            // `grant` gives when the budget allows.
            unacked: if end_stream {
                0
            } else {
                STREAM_WINDOW - initial
            },
            full: STREAM_WINDOW,
            content_length,
            received: 0,
            held: 0,
            charge: Charge::none(),
            recv: Recv::Done,
            send_window: self.peer_window,
            send: Send::Waiting,
            head_only,
            expect_continue: false,
            continue_sent: false,
            queued: false,
            deadline: None,
            blocked_since: None,
            trailers: None,
        };
        if self.streams.capacity() == 0
            && self.released
            && Instant::now() < self.idle_since + KEEP_STREAMS
        {
            // The memory for streams was given back, and a request follows
            // soon after: keep it from now on.
            self.warm = true;
        }
        let slot = match self.free.pop() {
            Some(slot) => {
                self.streams[slot] = Some(stream);
                slot
            }
            None => {
                // Room for one stream at first (352 bytes), not the four
                // Rust's first allocation would make room for: most
                // connections have one request at a time, and an idle one
                // keeps this while it is warm.
                if self.streams.capacity() == 0 {
                    self.streams.reserve_exact(1);
                }
                self.streams.push(Some(stream));
                self.streams.len() - 1
            }
        };
        // Ids only grow, so the list stays sorted.
        self.ids.push((id, slot));
        slot
    }

    fn open_request<H: Handler>(
        &mut self,
        id: u32,
        end_stream: bool,
        mut req: Request,
        handler: &H,
    ) {
        let head_only = req.method() == "HEAD";
        let content_length = req.head.content_length;
        let expect_continue = req.head.expect_continue;
        let slot = self.open(id, end_stream, content_length, head_only);
        let request_timeout = self.cfg.request_timeout;
        let max_body = self.cfg.max_body_size as u64;
        if end_stream {
            if content_length.is_some_and(|cl| cl != 0) {
                let _ = self.reset(slot, Reason::Protocol);
                return;
            }
            self.push_start(slot, req);
            return;
        }
        let Ok(stream_body) = catching(|| handler.stream_body(&req)) else {
            self.handler_panicked(slot);
            return;
        };
        match stream_body {
            Some(limit) => {
                if content_length.is_some_and(|cl| cl > limit) {
                    let _ = self.answer_status(slot, 413);
                    return;
                }
                let pipe = Rc::new(Pipe::new(content_length));
                req.body = BodyBytes::Stream(pipe.clone());
                let st = self.stream(slot).expect("just opened");
                st.recv = Recv::Pipe {
                    pipe,
                    pending: Vec::new(),
                    limit,
                    taken: 0,
                    clock: RateClock::default(),
                };
                st.expect_continue = expect_continue;
                self.push_start(slot, req);
            }
            None => {
                if content_length.is_some_and(|cl| cl > max_body) {
                    let _ = self.answer_status(slot, 413);
                    return;
                }
                // Refused before its body is read if the worker's budget for
                // requests cannot take it (at least one byte of it, when no
                // length is announced).
                let buffered_limit = self.cfg.buffered_limit();
                if content_length.is_some_and(|cl| cl > buffered_limit) {
                    let _ = self.answer_status(slot, 413);
                    return;
                }
                if !budget::fits(content_length.unwrap_or(1), buffered_limit) {
                    budget::note_refused(buffered_limit);
                    self.refuse(slot);
                    return;
                }
                let st = self.stream(slot).expect("just opened");
                st.recv = Recv::Buffer(req);
                st.deadline = Some(Instant::now() + request_timeout);
                if expect_continue {
                    st.continue_sent = true;
                    self.write_status(id, 100, false);
                }
            }
        }
    }

    fn on_priority(&mut self, head: Head, payload: &[u8]) -> Result<(), ConnError> {
        if head.stream == 0 {
            return Err(protocol("PRIORITY on stream 0"));
        }
        if payload.len() != 5 {
            return Err(frame_size("PRIORITY with a length other than 5"));
        }
        self.cheap()?;
        if frame::dependency(payload) == head.stream {
            return match self.slot_of(head.stream) {
                Some(slot) => self.reset(slot, Reason::Protocol),
                None if head.stream > self.last_id => {
                    // Never opened: nothing to reset, but the stream is
                    // closed from now on.
                    self.last_id = head.stream;
                    self.reset_closed(head.stream, Reason::Protocol)
                }
                None => Ok(()),
            };
        }
        // Priorities are advice; giong sends streams in turn.
        Ok(())
    }

    fn on_rst(&mut self, head: Head, payload: &[u8]) -> Result<(), ConnError> {
        if payload.len() != 4 {
            return Err(frame_size("RST_STREAM with a length other than 4"));
        }
        if head.stream == 0 {
            return Err(protocol("RST_STREAM on stream 0"));
        }
        match self.slot_of(head.stream) {
            Some(slot) => {
                let answered = self
                    .stream(slot)
                    .is_some_and(|st| matches!(st.send, Send::Done));
                self.remove(slot, Failure::Reset, false);
                if !answered {
                    // A stream cancelled before its answer: the rapid reset.
                    self.reset_budget()?;
                }
                Ok(())
            }
            None if head.stream > self.last_id => {
                Err(protocol("RST_STREAM on a stream that was never opened"))
            }
            None => self.cheap(),
        }
    }

    fn on_settings(&mut self, head: Head, payload: &[u8]) -> Result<(), ConnError> {
        if head.stream != 0 {
            return Err(protocol("SETTINGS on a stream other than 0"));
        }
        if head.has(frame::ACK) {
            if !payload.is_empty() {
                return Err(frame_size("SETTINGS acknowledgement with a payload"));
            }
            // A change is sent only once everything before it has been
            // acknowledged, so there is no doubt which SETTINGS this is for.
            if !self.settings_acked {
                self.settings_acked = true;
                self.grant_due = true;
            } else if self.first_window == FirstWindow::Opening {
                self.first_window = FirstWindow::Open;
            } else if self.first_window == FirstWindow::Closing {
                // From here on the client counts without the first window,
                // for the streams it has open too (RFC 9113, section 6.9.2):
                // they are owed it.
                self.first_window = FirstWindow::Closed;
                self.look_at = Instant::now() + TIGHT_FOR;
                for &(_, slot) in &self.ids {
                    if let Some(st) = self.streams[slot].as_mut() {
                        st.recv_window -= i64::from(STREAM_WINDOW);
                        st.unacked += STREAM_WINDOW;
                    }
                }
                self.grant_due = true;
            }
            return self.cheap();
        }
        if payload.len() % 6 != 0 {
            return Err(frame_size(
                "SETTINGS with a length that is not a multiple of 6",
            ));
        }
        if self.settings_seen {
            self.cheap()?;
        }
        self.settings_seen = true;
        // The stream windows move once per frame, by the last
        // INITIAL_WINDOW_SIZE in it: a frame can hold thousands, and moving
        // every stream for each would cost streams x entries. Taken in
        // order, the largest one would have overflowed first: it is the one
        // checked.
        let mut initial = None;
        let mut largest = i64::MIN;
        for setting in payload.chunks_exact(6) {
            let id = u16::from_be_bytes([setting[0], setting[1]]);
            let value = frame::read_u32(&setting[2..]);
            match id {
                frame::HEADER_TABLE_SIZE => self.encoder.set_limit(value as usize),
                frame::ENABLE_PUSH if value > 1 => {
                    return Err(protocol("SETTINGS_ENABLE_PUSH other than 0 or 1"))
                }
                frame::INITIAL_WINDOW_SIZE => {
                    let value = i64::from(value);
                    if value > frame::MAX_WINDOW {
                        return Err(flow_control("SETTINGS_INITIAL_WINDOW_SIZE above 2^31-1"));
                    }
                    initial = Some(value);
                    largest = largest.max(value);
                }
                frame::MAX_FRAME_SIZE => {
                    if !(frame::DEFAULT_FRAME_SIZE as u32..=frame::MAX_FRAME_SIZE_LIMIT)
                        .contains(&value)
                    {
                        return Err(protocol("SETTINGS_MAX_FRAME_SIZE out of range"));
                    }
                    self.peer_frame = value as usize;
                }
                // Advisory, or not for a server; unknown ones are ignored.
                _ => {}
            }
        }
        if let Some(value) = initial {
            let delta = value - self.peer_window;
            let largest = largest - self.peer_window;
            self.peer_window = value;
            let slots: Vec<usize> = self.ids.iter().map(|&(_, slot)| slot).collect();
            for slot in slots {
                let Some(st) = self.stream(slot) else {
                    continue;
                };
                if st.send_window + largest > frame::MAX_WINDOW {
                    return Err(flow_control("a stream window grew above 2^31-1"));
                }
                st.send_window += delta;
                #[cfg(test)]
                WINDOW_MOVES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.enqueue(slot);
            }
        }
        self.reserve_out();
        frame::write_settings_ack(&mut self.out);
        Ok(())
    }

    fn on_ping(&mut self, head: Head, payload: &[u8]) -> Result<(), ConnError> {
        if head.stream != 0 {
            return Err(protocol("PING on a stream other than 0"));
        }
        if payload.len() != 8 {
            return Err(frame_size("PING with a length other than 8"));
        }
        self.cheap()?;
        if head.has(frame::ACK) {
            return Ok(());
        }
        self.reserve_out();
        frame::write_ping(&mut self.out, true, payload);
        Ok(())
    }

    fn on_goaway(&mut self, head: Head) -> Result<(), ConnError> {
        if head.stream != 0 {
            return Err(protocol("GOAWAY on a stream other than 0"));
        }
        if head.len < 8 {
            return Err(frame_size("GOAWAY shorter than 8 bytes"));
        }
        // The client opens no more streams; those open are finished.
        self.go_away();
        Ok(())
    }

    /// A WINDOW_UPDATE that lets nothing be sent. A client gives window back
    /// as it reads the DATA frames of an answer, some of them a few KiB at a
    /// time, on the stream and on the connection; by then the rest of the
    /// answer is often on its way already, or the stream is closed. Such
    /// frames are a client reading, however fast the answers go out, so
    /// every DATA frame sent pays for `WINDOW_UPDATES_PER_DATA` of them.
    /// Only what a client sends beyond that are frames that do no work.
    fn late_window_update(&mut self) -> Result<(), ConnError> {
        if self.window_credit > 0 {
            self.window_credit -= 1;
            Ok(())
        } else {
            self.cheap()
        }
    }

    fn on_window_update(&mut self, head: Head, payload: &[u8]) -> Result<(), ConnError> {
        if payload.len() != 4 {
            return Err(frame_size("WINDOW_UPDATE with a length other than 4"));
        }
        let increment = i64::from(frame::read_u32(payload) & 0x7fff_ffff);
        if head.stream == 0 {
            if increment == 0 {
                return Err(protocol("WINDOW_UPDATE of 0 on the connection"));
            }
            self.conn_send += increment;
            if self.conn_send > frame::MAX_WINDOW {
                return Err(flow_control("the connection window grew above 2^31-1"));
            }
            // Streams the connection window holds back stay in the queue,
            // so there is nothing to wake; with none, the frame did nothing.
            if self.queue.is_empty() {
                self.late_window_update()?;
            }
            return Ok(());
        }
        let Some(slot) = self.slot_of(head.stream) else {
            if head.stream > self.last_id {
                return Err(protocol("WINDOW_UPDATE on a stream that was never opened"));
            }
            return self.late_window_update();
        };
        if increment == 0 {
            return self.reset(slot, Reason::Protocol);
        }
        if !self.stream(slot).is_some_and(|st| st.has_data()) {
            self.late_window_update()?;
        }
        let Some(st) = self.stream(slot) else {
            return Ok(());
        };
        st.send_window += increment;
        if st.send_window > frame::MAX_WINDOW {
            return self.reset(slot, Reason::FlowControl);
        }
        self.enqueue(slot);
        Ok(())
    }

    // ---------------------------------------------------------- streams

    /// Resets an open stream: a stream error.
    fn reset(&mut self, slot: usize, reason: Reason) -> Result<(), ConnError> {
        let Some(st) = self.stream(slot) else {
            return Ok(());
        };
        let id = st.id;
        self.reserve_out();
        frame::write_rst(&mut self.out, id, reason);
        // What a handler still reading the body is told.
        let failure = match reason {
            // The client stopped reading the response.
            Reason::Cancel => Failure::Cut,
            // The response broke off on our side.
            Reason::Internal => Failure::Abandoned,
            // The client broke a rule of the stream.
            _ => Failure::Malformed,
        };
        self.remove(slot, failure, true);
        self.reset_budget()
    }

    /// Refuses the stream in `slot`, whose handler has not run, with
    /// `REFUSED_STREAM`: the worker holds as many request bytes as it may.
    /// The client may send the request again. Not counted against the
    /// client's budget for resets: the refusal is the server's doing.
    fn refuse(&mut self, slot: usize) {
        let Some(st) = self.stream(slot) else {
            return;
        };
        let id = st.id;
        self.reserve_out();
        frame::write_rst(&mut self.out, id, Reason::RefusedStream);
        self.remove(slot, Failure::Abandoned, true);
    }

    /// Refuses a new stream with `REFUSED_STREAM`: over the stream limit,
    /// or a body the worker has no room for yet. Until the client has our
    /// SETTINGS it cannot know the limit, and a first flight of many
    /// streams is within the protocol (RFC 9113, section 6.5.2): such a
    /// refusal counts as a frame that does no work, not as a reset.
    fn refuse_new(&mut self, id: u32) -> Result<(), ConnError> {
        if self.settings_acked {
            return self.reset_closed(id, Reason::RefusedStream);
        }
        self.reserve_out();
        frame::write_rst(&mut self.out, id, Reason::RefusedStream);
        self.remember_closed(id, true);
        self.cheap()
    }

    /// Refuses a new stream with `REFUSED_STREAM` because the worker
    /// refuses part of its new work (`Server::max_queue_delay`, or the
    /// runtime's memory limit, `giong::Builder::memory_limit`). Counted
    /// neither as a reset nor as a frame that does no work: the refusal is
    /// the server's doing, and the client is right to send the request
    /// again.
    fn refuse_overloaded(&mut self, id: u32) {
        self.reserve_out();
        frame::write_rst(&mut self.out, id, Reason::RefusedStream);
        self.remember_closed(id, true);
    }

    /// Resets a stream that has no slot (refused, or closed already).
    fn reset_closed(&mut self, id: u32, reason: Reason) -> Result<(), ConnError> {
        self.reserve_out();
        frame::write_rst(&mut self.out, id, reason);
        self.remember_closed(id, true);
        self.reset_budget()
    }

    fn remember_closed(&mut self, id: u32, by_us: bool) {
        if self.closed.len() == CLOSED_MEMORY {
            self.closed.pop_front();
        }
        self.closed.push_back((id, by_us));
    }

    /// Drops a stream and its handler. A body still being read ends with
    /// `failure`.
    fn remove(&mut self, slot: usize, failure: Failure, by_us: bool) {
        let Some(st) = self.streams.get_mut(slot).and_then(Option::take) else {
            return;
        };
        self.held -= st.held;
        self.grant_due |= st.held > 0;
        self.unsent -= st.unsent();
        if let Recv::Pipe { pipe, .. } = &st.recv {
            pipe.finish(Err(failure));
        }
        if !self.starts.is_empty() {
            self.starts.retain(|&(queued, _)| queued != slot);
        }
        if let Ok(i) = self.ids.binary_search_by_key(&st.id, |&(id, _)| id) {
            self.ids.remove(i);
        }
        self.free.push(slot);
        self.events.push(Event::Stop(slot));
        self.remember_closed(st.id, by_us);
        if self.ids.is_empty() {
            self.idle_since = Instant::now();
        }
    }

    /// Closes the stream if both sides are done. One whose response went
    /// out before its request ended is told to stop sending.
    fn close_if_done(&mut self, slot: usize) {
        let Some(st) = self.stream(slot) else {
            return;
        };
        if !matches!(st.send, Send::Done) {
            return;
        }
        if st.remote_done {
            self.remove(slot, Failure::Abandoned, false);
        } else {
            let id = st.id;
            self.reserve_out();
            frame::write_rst(&mut self.out, id, Reason::NoError);
            self.remove(slot, Failure::Abandoned, true);
        }
    }

    fn end_pipe(&mut self, slot: usize, end: Result<(), Failure>) {
        if let Some(st) = self.stream(slot) {
            if let Recv::Pipe { pipe, .. } = mem::replace(&mut st.recv, Recv::Done) {
                pipe.finish(end);
            }
            st.deadline = None;
        }
        self.drop_held(slot);
    }

    /// The body bytes of the stream in `slot` are no longer held.
    fn drop_held(&mut self, slot: usize) {
        if let Some(st) = self.stream(slot) {
            st.charge.shrink_to(0);
            let held = mem::take(&mut st.held);
            self.held -= held;
            self.grant_due |= held > 0;
        }
    }

    fn enqueue(&mut self, slot: usize) {
        let Some(st) = self.stream(slot) else {
            return;
        };
        if !st.queued && st.sendable() {
            st.queued = true;
            self.queue.push_back(slot);
        } else if st.has_data() && st.send_window <= 0 {
            // Held back by the client's flow control from the start.
            st.blocked_since.get_or_insert_with(Instant::now);
        }
    }

    /// Writes a response that is only a status, without calling the
    /// handler (413, 431, 417, 408).
    fn answer_status(&mut self, slot: usize, status: u16) -> Result<(), ConnError> {
        let Some(st) = self.stream(slot) else {
            return Ok(());
        };
        if !matches!(st.send, Send::Waiting) {
            return Ok(());
        }
        st.send = Send::Done;
        st.deadline = None;
        let id = st.id;
        self.write_status(id, status, true);
        self.end_pipe(slot, Err(Failure::Abandoned));
        self.close_if_done(slot);
        Ok(())
    }

    fn write_status(&mut self, id: u32, status: u16, end_stream: bool) {
        let mut block = take_buffer();
        self.encoder.begin(&mut block);
        self.encoder.status(status, &mut block);
        if status >= 200 {
            self.encoder
                .known(Known::DATE, &crate::date::now(), Index::Yes, &mut block);
            if end_stream && status != 204 && status != 304 {
                self.encoder
                    .known(Known::CONTENT_LENGTH, b"0", Index::Yes, &mut block);
            }
        }
        self.reserve_out();
        frame::write_headers(&mut self.out, id, &block, end_stream, self.peer_frame);
        give_buffer(block);
    }

    /// The handler of the stream in `slot` answered.
    pub(crate) fn respond(&mut self, slot: usize, mut resp: Response) {
        let Some(st) = self.stream(slot) else {
            return;
        };
        if !matches!(st.send, Send::Waiting) {
            return;
        }
        let (id, head_only) = (st.id, st.head_only);
        let status = resp.status();
        let bodiless = matches!(status, 204 | 304);
        let body = resp.take_body();
        let streaming = body.is_stream();
        let end_stream = head_only || bodiless || (!streaming && body.is_empty());

        let mut block = take_buffer();
        self.encoder.begin(&mut block);
        self.encoder.status(status, &mut block);
        self.encoder
            .known(Known::DATE, &crate::date::now(), Index::Yes, &mut block);
        if !bodiless && !streaming {
            let mut digits = [0; 20];
            let digits = itoa(body.len(), &mut digits);
            self.encoder
                .known(Known::CONTENT_LENGTH, digits, Index::No, &mut block);
        }
        let mut name = mem::take(&mut self.name);
        for (n, v) in resp.header_fields() {
            name.clear();
            name.extend(n.iter().map(u8::to_ascii_lowercase));
            if matches!(
                &name[..],
                b"keep-alive" | b"proxy-connection" | b"upgrade" | b"te"
            ) {
                continue;
            }
            let index = if name == b"set-cookie" {
                Index::Never
            } else if v.len() > 256 {
                Index::No
            } else {
                Index::Yes
            };
            self.encoder.field(&name, v, index, &mut block);
        }
        self.name = name;
        self.reserve_out();
        frame::write_headers(&mut self.out, id, &block, end_stream, self.peer_frame);
        give_buffer(block);

        let Some(st) = self.stream(slot) else {
            return;
        };
        if end_stream {
            // A streamed body that is not sent is dropped here, which tells
            // its sender.
            drop(body);
            st.send = Send::Done;
            self.close_if_done(slot);
            return;
        }
        st.send = match body {
            Body::Stream(body) => Send::Stream {
                body,
                piece: Piece::default(),
                at: 0,
            },
            Body::File(file) => Send::File {
                next: file.offset(),
                left: file.len(),
                file,
                piece: Vec::new(),
                at: 0,
                reading: None,
            },
            body => Send::Bytes { body, at: 0 },
        };
        let unsent = st.unsent();
        self.unsent += unsent;
        self.service(slot);
        self.enqueue(slot);
    }

    /// Moves what can move on the stream in `slot` without the handler:
    /// request body pieces into its pipe, response pieces out of its body.
    /// Called when the slot's waker fires.
    pub(crate) fn service(&mut self, slot: usize) {
        let waker = self.wakers.get(slot).clone();
        let request_timeout = self.cfg.request_timeout;
        let min_rate = self.cfg.min_body_rate;
        let mut interim = None;
        let mut ended = false;
        let mut aborted = false;
        let mut trailers = None;
        let mut released = 0;
        let mut fed = false;
        let Some(st) = self.stream(slot) else {
            return;
        };
        if let Recv::Pipe {
            pipe,
            pending,
            taken,
            clock,
            ..
        } = &mut st.recv
        {
            if st.expect_continue && !st.continue_sent && pipe.poll_asked(&waker) {
                st.continue_sent = true;
                interim = Some(st.id);
            }
            if !pending.is_empty() {
                if let Err(back) = pipe.offer(mem::take(pending), &waker) {
                    *pending = back;
                }
            }
            let now_taken = pipe.poll_taken(&waker);
            let newly = now_taken - *taken;
            st.unacked += newly as u32;
            released = newly.min(st.held);
            st.held -= released;
            *taken = now_taken;
            if st.remote_done && pending.is_empty() {
                pipe.finish_with(Ok(()), st.trailers.take().map(|t| *t));
                st.recv = Recv::Done;
                st.deadline = None;
            } else if pending.is_empty() && !st.remote_done {
                // The handler waits for the client, once it has asked for
                // the body: until then a client that sent `expect:
                // 100-continue` waits for the server, and the time is the
                // handler's (as over HTTP/1.1, whose body is not read
                // before the handler asks).
                if st.deadline.is_none() && pipe.poll_asked(&waker) {
                    let now = Instant::now();
                    let (wait, _) = min_rate.wait(clock, request_timeout);
                    st.deadline = Some(now + wait);
                    if min_rate.is_on() {
                        clock.start(now);
                    }
                }
            } else {
                st.deadline = None;
            }
        }
        // Only these two take more to send here.
        let mut unsent = (0, 0);
        if matches!(st.send, Send::Stream { .. } | Send::File { .. }) {
            unsent.0 = st.unsent();
            if let Send::Stream { body, piece, at } = &mut st.send {
                if *at >= piece.len() {
                    match body.poll_next(&waker) {
                        Poll::Ready(Next::Piece(next)) => {
                            *piece = next;
                            *at = 0;
                            fed = true;
                        }
                        Poll::Ready(Next::End(fields)) => {
                            trailers = fields;
                            ended = true;
                        }
                        Poll::Ready(Next::Aborted) => aborted = true,
                        Poll::Pending => {}
                    }
                } else if let Piece::Owned(piece) = piece {
                    // A small piece that has not left yet: the next small one
                    // goes into the same DATA frame.
                    if *at == 0 && piece.len() < DATA_FRAME {
                        fed = body.take_small(piece, DATA_FRAME - piece.len());
                    }
                }
            }
            if let Send::File {
                file,
                next,
                left,
                piece,
                at,
                reading,
            } = &mut st.send
            {
                if *at >= piece.len() {
                    match poll_file(file, next, left, piece, reading, &waker) {
                        Poll::Ready(Ok(true)) => *at = 0,
                        Poll::Ready(Ok(false)) => ended = true,
                        Poll::Ready(Err(_)) => aborted = true,
                        Poll::Pending => {}
                    }
                }
            }
            if ended {
                st.send = Send::End(trailers);
            }
            unsent.1 = st.unsent();
        }
        self.fed |= fed;
        self.unsent = self.unsent + unsent.1 - unsent.0;
        self.held -= released;
        if released > 0 {
            self.grant_due = true;
        }
        if let Some(id) = interim {
            self.write_status(id, 100, false);
        }
        if aborted {
            // Without END_STREAM, so the client sees an incomplete body.
            let _ = self.reset(slot, Reason::Internal);
            return;
        }
        self.enqueue(slot);
    }

    /// Streams start without a window (see [`FirstWindow`]).
    fn tight(&self) -> bool {
        self.first_window == FirstWindow::Closed
    }

    /// Takes back the window that streams start with (see [`FirstWindow`]).
    fn tighten(&mut self) {
        self.change_first_window(0);
        self.first_window = FirstWindow::Closing;
    }

    /// Lets streams start with a window again, once the connection has been
    /// tight for a while and every body has arrived.
    fn loosen(&mut self) {
        if !self.tight() || self.peer_closed || self.look_at > Instant::now() {
            return;
        }
        let arriving = |&(_, slot): &(u32, usize)| {
            let stream = self.streams[slot].as_ref();
            stream.is_some_and(|st| !st.remote_done)
        };
        if self.ids.iter().any(arriving) {
            return;
        }
        self.change_first_window(STREAM_WINDOW);
        self.first_window = FirstWindow::Opening;
    }

    fn change_first_window(&mut self, to: u32) {
        self.reserve_out();
        frame::write_settings(&mut self.out, &[(frame::INITIAL_WINDOW_SIZE, to)]);
        self.look_at = Instant::now() + SETTINGS_ACK_TIMEOUT;
    }

    /// Grants back flow-control window for data dealt with.
    ///
    /// The connection's window comes back as soon as the data is received,
    /// as long as the bodies held and what the client may still send stay
    /// within the budget. A client left short of it by bodies that arrive
    /// side by side gets a tight connection (see [`FirstWindow`]), where it always
    /// comes back and the windows of the streams are the bound.
    ///
    /// A stream gets more only while the bodies held and the windows open
    /// for more of them stay within the budget; except the oldest stream
    /// still receiving, so that one body always makes progress, and except
    /// the share kept for a body its handler reads as a stream, so that a
    /// stream that is read is never left without window by the others.
    fn grant(&mut self) {
        self.grant_due = false;
        if self.failed {
            return;
        }
        let receiving = |st: &Stream| !st.remote_done && !matches!(st.recv, Recv::Done);
        // The streams the client still sends on, those of them that receive a
        // body, and what the oldest of these holds.
        let (mut sending, mut bodies, mut oldest_holds) = (0, 0, 0);
        for &(_, slot) in &self.ids {
            if let Some(st) = self.streams[slot].as_ref().filter(|st| !st.remote_done) {
                sending += 1;
                if receiving(st) {
                    if bodies == 0 {
                        oldest_holds = st.held;
                    }
                    bodies += 1;
                }
            }
        }
        if !self.tight() {
            let room = self.budget.saturating_sub(self.held);
            let room = room.min(u64::from(CONN_WINDOW)) as i64;
            let more = (room - self.conn_recv).clamp(0, i64::from(self.conn_unacked)) as u32;
            let short = self.conn_recv < i64::from(CONN_WINDOW / 4) && bodies > 0;
            let alone = self.held <= oldest_holds;
            if more >= CONN_WINDOW / 4 || (more > 0 && short && alone) {
                self.grant_connection(more);
            } else if short && !alone && self.settings_acked && self.first_window.acknowledged() {
                self.tighten();
            }
        }
        if self.tight() && self.conn_unacked >= CONN_WINDOW / 4 {
            self.grant_connection(self.conn_unacked);
        }
        if sending == 0 {
            return;
        }
        let max_body = self.cfg.max_body_size as u64;
        // What the budget sets aside for a body that arrives: its window, or
        // its share when that is larger. The wide window of a body that was
        // alone does not count in full, or it would keep the ones that come
        // after it waiting.
        let share = i64::from(if self.tight() {
            share(self.cfg)
        } else {
            STREAM_WINDOW
        });
        let reserved = |window: i64| window.min(i64::from(STREAM_WINDOW)).max(share) as u64;
        let mut committed = self.held;
        for &(_, slot) in &self.ids {
            if let Some(st) = self.streams[slot].as_ref().filter(|st| receiving(st)) {
                committed += reserved(st.recv_window);
            }
        }
        let mut oldest = true;
        for &(id, slot) in &self.ids {
            let Some(st) = self.streams[slot].as_mut() else {
                continue;
            };
            if st.remote_done {
                continue;
            }
            let holds = receiving(st);
            let first = holds && oldest;
            if holds {
                oldest = false;
                st.widen(bodies == 1);
            }
            if st.unacked == 0 {
                continue;
            }
            // A body received in full before the handler runs gets no more
            // than its limit.
            if matches!(st.recv, Recv::Buffer(_)) && st.received >= max_body {
                continue;
            }
            // No more than the rest of the body, if its length is known.
            let mut more = st.unacked;
            if let Some(len) = st.content_length.filter(|_| holds) {
                let rest = len.saturating_sub(st.received).min(1 << 31) as i64;
                more = more.min((rest - st.recv_window).max(0) as u32);
                if more == 0 {
                    continue;
                }
            }
            if st.unacked < st.full / 4 && st.recv_window >= i64::from(st.full / 2) {
                continue;
            }
            if holds && !first {
                let before = reserved(st.recv_window);
                let after = reserved(st.recv_window + i64::from(more));
                if committed + (after - before) > self.budget {
                    // The budget has no room for all of it: what room there
                    // is, unless that is less than a frame. A streamed body
                    // gets its share back whatever the others hold, once it
                    // has used half of it, so that a stream whose handler
                    // keeps reading goes on beside bodies that fill the
                    // budget.
                    let room = self.budget.saturating_sub(committed);
                    let shared = matches!(st.recv, Recv::Pipe { .. });
                    if room < MAX_FRAME as u64 && !(shared && st.recv_window <= share / 2) {
                        continue;
                    }
                    // From a window that may be negative (see [`FirstWindow`]).
                    let most = (before + room) as i64 - st.recv_window;
                    more = more.min(u32::try_from(most).unwrap_or(u32::MAX));
                }
            }
            let before = reserved(st.recv_window);
            if self.out.capacity() == 0 {
                self.out = take_buffer();
            }
            frame::write_window_update(&mut self.out, id, more);
            st.recv_window += i64::from(more);
            st.unacked -= more;
            if holds {
                committed += reserved(st.recv_window) - before;
            }
        }
    }

    fn grant_connection(&mut self, more: u32) {
        self.reserve_out();
        frame::write_window_update(&mut self.out, 0, more);
        self.conn_recv += i64::from(more);
        self.conn_unacked -= more;
    }

    /// Adds DATA frames to the output, a frame per stream in turn, until
    /// the output is full or no stream can send.
    pub(crate) fn fill(&mut self) {
        if self.grant_due {
            self.reserve_out();
            self.grant();
        }
        let now = Instant::now();
        while self.out.len() < OUT_SHORT_HIGH && !self.failed {
            let Some(&slot) = self.queue.front() else {
                break;
            };
            let conn_send = self.conn_send;
            let peer_frame = self.peer_frame;
            let Some(st) = self.streams[slot].as_mut() else {
                self.queue.pop_front();
                continue;
            };
            if self.out.len() >= OUT_HIGH && !st.send.short() {
                break;
            }
            let needs_window = st.has_data();
            if needs_window && conn_send <= 0 {
                // All data waits for the connection window; the end of a
                // body, which takes none, goes ahead of it.
                let mut end = None;
                for (i, &slot) in self.queue.iter().enumerate() {
                    match self.streams[slot].as_mut() {
                        Some(st) if st.has_data() => {
                            st.blocked_since.get_or_insert(now);
                        }
                        _ => {
                            end = Some(i);
                            break;
                        }
                    }
                }
                let Some(slot) = end.and_then(|i| self.queue.remove(i)) else {
                    break;
                };
                self.queue.push_front(slot);
                continue;
            }
            self.queue.pop_front();
            st.queued = false;
            let window = st.send_window.min(conn_send).max(0) as usize;
            let limit = DATA_FRAME.min(peer_frame).min(window);
            let id = st.id;
            let mut sent = 0;
            let mut end = false;
            match &mut st.send {
                Send::Bytes { body, at } => {
                    let bytes = body.as_bytes();
                    let n = (bytes.len() - *at).min(limit);
                    end = *at + n == bytes.len();
                    if n > 0 || end {
                        let flags = if end { frame::END_STREAM } else { 0 };
                        frame::write_head(&mut self.out, n, frame::DATA, flags, id);
                        self.out.extend_from_slice(&bytes[*at..*at + n]);
                        *at += n;
                        sent = n;
                    }
                }
                Send::Stream { piece, at, .. } => {
                    let n = (piece.len() - *at).min(limit);
                    if n > 0 {
                        frame::write_head(&mut self.out, n, frame::DATA, 0, id);
                        self.out.extend_from_slice(&piece[*at..*at + n]);
                        *at += n;
                        sent = n;
                    }
                    if *at == piece.len() {
                        // Let go now, not when the next piece comes: a quiet
                        // stream would keep the last event, shared or not.
                        *piece = Piece::default();
                        *at = 0;
                    }
                }
                Send::File { piece, at, .. } => {
                    let n = (piece.len() - *at).min(limit);
                    if n > 0 {
                        frame::write_head(&mut self.out, n, frame::DATA, 0, id);
                        self.out.extend_from_slice(&piece[*at..*at + n]);
                        *at += n;
                        sent = n;
                    }
                }
                Send::End(None) => {
                    frame::write_head(&mut self.out, 0, frame::DATA, frame::END_STREAM, id);
                    end = true;
                }
                Send::End(Some(trailers)) => {
                    let mut block = take_buffer();
                    self.encoder.begin(&mut block);
                    for (name, value) in trailers.iter() {
                        let index = if value.len() > 256 {
                            Index::No
                        } else {
                            Index::Yes
                        };
                        self.encoder
                            .field(name.as_bytes(), value, index, &mut block);
                    }
                    frame::write_headers(&mut self.out, id, &block, true, peer_frame);
                    give_buffer(block);
                    end = true;
                }
                Send::Waiting | Send::Done => {}
            }
            st.send_window -= sent as i64;
            self.conn_send -= sent as i64;
            if sent > 0 {
                self.window_credit = self.window_credit.saturating_add(WINDOW_UPDATES_PER_DATA);
                st.blocked_since = None;
                // What went out of an owned body or a piece no longer
                // counts; a `&'static` body never did.
                if !matches!(
                    st.send,
                    Send::Bytes {
                        body: Body::Static(_),
                        ..
                    }
                ) {
                    self.out_unsent += sent as u64;
                }
            }
            if end {
                st.send = Send::Done;
                self.close_if_done(slot);
                continue;
            }
            if st.has_data() {
                if st.send_window > 0 {
                    st.queued = true;
                    self.queue.push_back(slot);
                } else {
                    st.blocked_since.get_or_insert(now);
                }
            } else if matches!(st.send, Send::Stream { .. } | Send::File { .. }) {
                // The piece is out: ask the producer, or the file, for the
                // next one.
                self.service(slot);
            }
        }
    }

    // ------------------------------------------------------------- time

    /// The client owes us an acknowledgement of SETTINGS.
    fn unacknowledged(&self) -> bool {
        !self.settings_acked || !self.first_window.acknowledged()
    }

    /// The next moment something times out.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let mut at = |t: Instant| next = Some(next.map_or(t, |n| n.min(t)));
        if let Some(block) = &self.block {
            at(block.deadline);
        }
        let looks = if self.peer_closed {
            !self.ids.is_empty()
        } else {
            self.unacknowledged() && !self.failed
        };
        if looks {
            at(self.look_at);
        }
        if self.ids.is_empty() {
            if self.goaway.is_none() {
                at(self.idle_since + self.cfg.idle_timeout);
            }
            if self.keeps_streams() {
                at(self.idle_since + KEEP_STREAMS);
            }
        }
        for &(_, slot) in &self.ids {
            if let Some(st) = &self.streams[slot] {
                if let Some(deadline) = st.deadline {
                    at(deadline);
                }
                if let Some(since) = st.blocked_since {
                    at(since + self.blocked_limit());
                }
            }
        }
        next
    }

    /// How long a response may wait for the client's flow control:
    /// `write_timeout`, or nothing once the client closed its side, since
    /// it can no longer open the window.
    fn blocked_limit(&self) -> Duration {
        if self.peer_closed {
            Duration::ZERO
        } else {
            self.cfg.write_timeout
        }
    }

    /// Handles what timed out by `now`.
    pub(crate) fn on_timer(&mut self, now: Instant) {
        let min_rate = self.cfg.min_body_rate;
        if self.look_at <= now && self.unacknowledged() && !self.peer_closed {
            self.fail(ConnError {
                reason: Reason::SettingsTimeout,
                code: Code::Http2Protocol,
                detail: "the client did not acknowledge the server's SETTINGS within 10 s",
            });
            return;
        }
        if self.block.as_ref().is_some_and(|b| b.deadline <= now) {
            self.fail(protocol(
                "a header block was not finished within the request timeout",
            ));
            return;
        }
        if self.ids.is_empty() && self.keeps_streams() && self.idle_since + KEEP_STREAMS <= now {
            self.release_streams();
        }
        if self.ids.is_empty()
            && self.goaway.is_none()
            && self.idle_since + self.cfg.idle_timeout <= now
        {
            self.go_away();
            return;
        }
        if self.peer_closed && self.look_at <= now {
            self.reserve_out();
            frame::write_ping(&mut self.out, false, &[0; 8]);
            self.look_at = now + self.probe_after();
        }
        let write_timeout = self.blocked_limit();
        let slots: Vec<usize> = self.ids.iter().map(|&(_, slot)| slot).collect();
        for slot in slots {
            let Some(st) = self.stream(slot) else {
                continue;
            };
            if st
                .blocked_since
                .is_some_and(|since| since + write_timeout <= now)
            {
                // The client's flow control has held the response back
                // for too long.
                let _ = self.reset(slot, Reason::Cancel);
                continue;
            }
            let Some(st) = self.stream(slot) else {
                continue;
            };
            if !st.deadline.is_some_and(|deadline| deadline <= now) {
                continue;
            }
            st.deadline = None;
            match st.recv {
                Recv::Buffer(_) => {
                    st.recv = Recv::Done;
                    self.drop_held(slot);
                    let _ = self.answer_status(slot, 408);
                }
                Recv::Pipe { clock, .. } => {
                    let failure = if clock.too_slow(min_rate, now) {
                        Failure::TooSlow(min_rate.per_sec)
                    } else {
                        Failure::Cut
                    };
                    self.end_pipe(slot, Err(failure));
                }
                Recv::Done => {}
            }
        }
    }

    /// Bytes of state this connection keeps between requests: for the
    /// memory measurements.
    #[allow(dead_code)]
    pub(crate) fn heap_bytes(&self) -> usize {
        self.decoder.heap_bytes()
            + self.encoder.heap_bytes()
            + self.out.capacity()
            + self.streams.capacity() * mem::size_of::<Option<Stream>>()
    }

    /// With no stream open: gives back the output buffer if it is empty,
    /// and the memory for streams unless requests have been following one
    /// another (then the timer does, after `KEEP_STREAMS`).
    pub(crate) fn release(&mut self) {
        if self.out.is_empty() && self.out.capacity() > 0 {
            give_buffer(mem::take(&mut self.out));
        }
        if !self.warm {
            self.release_streams();
        }
    }

    /// Memory for streams is kept: the connection has had streams, and has
    /// not given it back yet.
    pub(crate) fn keeps_streams(&self) -> bool {
        self.streams.capacity() > 0
    }

    /// With no stream open: gives back the memory kept for streams, so that
    /// an idle connection holds little more than its HPACK tables. Kept
    /// while requests follow one another, which then allocate nothing for
    /// it; given back once the connection has been idle for `KEEP_STREAMS`.
    fn release_streams(&mut self) {
        if self.ids.is_empty() && self.events.is_empty() && self.streams.capacity() > 0 {
            self.warm = false;
            self.released = true;
            self.starts_shrunk = false;
            self.keep_starts = false;
            self.streams = Vec::new();
            self.free = Vec::new();
            self.ids = Vec::new();
            self.queue = VecDeque::new();
            self.starts = VecDeque::new();
            self.events = Vec::new();
            self.name = Vec::new();
            self.wakers.release();
        }
    }
}

/// Reads the next piece of a file body into `piece`, starting the read if
/// none is in progress. `Ok(true)` when a piece was read, `Ok(false)` at the
/// end of the range; an error if the file cannot be read or ends before the
/// range does (`GIONG-E0201`), on which the stream is reset.
fn poll_file(
    file: &FileBody,
    next: &mut u64,
    left: &mut u64,
    piece: &mut Vec<u8>,
    reading: &mut Option<FileRead>,
    waker: &std::task::Waker,
) -> Poll<std::io::Result<bool>> {
    loop {
        if *left == 0 {
            return Poll::Ready(Ok(false));
        }
        let read = reading.get_or_insert_with(|| {
            let mut buf = mem::take(piece);
            buf.clear();
            buf.reserve(FILE_PIECE.min(*left) as usize);
            let (handle, at) = (file.file.clone(), *next);
            Box::pin(async move { handle.read_at(buf, at).await })
        });
        let (res, mut buf) = match read.as_mut().poll(&mut Context::from_waker(waker)) {
            Poll::Ready(done) => done,
            Poll::Pending => return Poll::Pending,
        };
        *reading = None;
        let n = match res {
            Ok(0) => {
                let error = giong::error::Error::new(
                    Code::FileTooShort,
                    format!(
                        "the file ended at byte {next}, {left} bytes short of the length the \
                         response announced"
                    ),
                    "take the length from the open file (Body::file does), and replace a file \
                     that is being served by renaming a new one over it, not by rewriting it.",
                );
                return Poll::Ready(Err(error.into()));
            }
            Ok(n) => (n as u64).min(*left),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                *piece = buf;
                continue;
            }
            Err(e) => return Poll::Ready(Err(e)),
        };
        buf.truncate(n as usize);
        *piece = buf;
        *next += n;
        *left -= n;
        return Poll::Ready(Ok(true));
    }
}

/// The decimal digits of `n`, written at the end of `buf`.
fn itoa(mut n: usize, buf: &mut [u8; 20]) -> &[u8] {
    let mut at = buf.len();
    loop {
        at -= 1;
        buf[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            return &buf[at..];
        }
    }
}

/// The traces of a connection's streams' requests while request tracing is
/// on (see `giong::observe::RequestTrace`), kept by slot in the worker's
/// `TRACES`: the entry's index plus one, 0 for none. Kept there and not in
/// the connection's future, so that tracing does not make idle connections
/// larger. Dropped with the connection's future, it frees its entry, and the
/// requests still followed count as abandoned.
///
/// A request is followed from its handler's start to its answer handed to
/// the connection: its arrival and the writing of its answer are not timed
/// on HTTP/2 yet.
struct Traces(u32);

thread_local! {
    /// The worker's HTTP/2 traces, by connection (see `Traces`); `None`
    /// marks a free entry, listed in `free`.
    static TRACES: RefCell<TraceSlab> = const {
        RefCell::new(TraceSlab {
            entries: Vec::new(),
            free: Vec::new(),
        })
    };
}

struct TraceSlab {
    entries: Vec<Option<Vec<Option<RequestTrace>>>>,
    free: Vec<u32>,
}

impl Traces {
    fn is_some(&self) -> bool {
        self.0 != 0
    }

    /// Runs `f` on this connection's traces, if it has any.
    fn with<R>(&self, f: impl FnOnce(&mut Vec<Option<RequestTrace>>) -> R) -> Option<R> {
        if self.0 == 0 {
            return None;
        }
        TRACES
            .try_with(|slab| {
                let mut slab = slab.borrow_mut();
                slab.entries
                    .get_mut(self.0 as usize - 1)
                    .and_then(Option::as_mut)
                    .map(f)
            })
            .ok()
            .flatten()
    }

    /// Takes the trace of the request in `slot`, if there is one. Dropped
    /// or finished only after the slab is released.
    fn take(&self, slot: usize) -> Option<RequestTrace> {
        self.with(|t| t.get_mut(slot).and_then(Option::take))
            .flatten()
    }

    /// Frees this connection's entry; the requests it still follows count
    /// as abandoned.
    fn clear(&mut self) {
        if self.0 == 0 {
            return;
        }
        let slot = mem::replace(&mut self.0, 0);
        let traces = TRACES
            .try_with(|slab| {
                let mut slab = slab.borrow_mut();
                let traces = slab
                    .entries
                    .get_mut(slot as usize - 1)
                    .and_then(Option::take);
                if traces.is_some() {
                    slab.free.push(slot - 1);
                }
                traces
            })
            .ok()
            .flatten();
        drop(traces);
    }
}

impl Drop for Traces {
    fn drop(&mut self) {
        if self.0 != 0 {
            self.clear();
        }
    }
}

/// Polls a handler through the trace of the request in `slot`, if it has
/// one. The trace is out of `TRACES` while the handler runs, which may
/// itself serve HTTP/2.
#[cold]
#[inline(never)]
fn poll_traced<R>(traces: &mut Traces, slot: usize, poll: impl FnOnce() -> R) -> R {
    match traces.take(slot) {
        Some(mut trace) => {
            let out = trace.poll(poll);
            traces.with(|t| t[slot] = Some(trace));
            out
        }
        None => poll(),
    }
}

/// Starts following the request in `slot`, if requests are traced.
#[cold]
#[inline(never)]
fn start_trace(traces: &mut Traces, slot: usize) {
    let Some(mut trace) = RequestTrace::start("h2") else {
        return;
    };
    trace.started();
    if traces.0 == 0 {
        traces.0 = TRACES
            .try_with(|slab| {
                let mut slab = slab.borrow_mut();
                if let Some(i) = slab.free.pop() {
                    slab.entries[i as usize] = Some(Vec::new());
                    return i + 1;
                }
                match u32::try_from(slab.entries.len()) {
                    Ok(i) if i < u32::MAX => {
                        slab.entries.push(Some(Vec::new()));
                        i + 1
                    }
                    _ => 0,
                }
            })
            .unwrap_or(0);
    }
    traces.with(|t| {
        if t.len() <= slot {
            t.resize_with(slot + 1, || None);
        }
        t[slot] = Some(trace);
    });
}

/// Drops the trace of the request in `slot`: counted as abandoned.
#[cold]
#[inline(never)]
fn drop_trace(traces: &mut Traces, slot: usize) {
    drop(traces.take(slot));
}

/// Ends the trace of the request in `slot`, answered with `status`.
#[cold]
#[inline(never)]
fn trace_answered(traces: &mut Traces, slot: usize, status: u16) {
    if let Some(mut trace) = traces.take(slot) {
        trace.responded(status);
        trace.finish();
    }
}

/// Drops the handlers of the streams that are gone.
fn stop_handlers<F>(s: &mut Session, tasks: &mut [Option<HeapFuture<F>>], traces: &mut Traces) {
    while let Some(event) = s.pop_event() {
        let Event::Stop(slot) = event;
        if let Some(task) = tasks.get_mut(slot) {
            drop_quietly(task.take());
        }
        if traces.is_some() {
            drop_trace(traces, slot);
        }
    }
}

/// Polls the handler of the stream in `slot`, if it has one, and sends its
/// answer. A handler that panics loses its stream only. Returns whether it
/// was answered.
fn poll_handler<F: Future<Output = Response>>(
    s: &mut Session,
    tasks: &mut [Option<HeapFuture<F>>],
    traces: &mut Traces,
    slot: usize,
) -> bool {
    let Some(Some(task)) = tasks.get_mut(slot) else {
        return false;
    };
    let waker = s.wakers.get(slot).clone();
    let mut cx = Context::from_waker(&waker);
    let polled = if !traces.is_some() {
        catching(|| Pin::new(task).poll(&mut cx))
    } else {
        poll_traced(traces, slot, || catching(|| Pin::new(task).poll(&mut cx)))
    };
    match polled {
        Ok(Poll::Pending) => return false,
        Ok(Poll::Ready(resp)) => {
            tasks[slot] = None;
            if traces.is_some() {
                trace_answered(traces, slot, resp.status());
            }
            s.respond(slot, resp);
        }
        Err(()) => {
            drop_quietly(tasks[slot].take());
            if traces.is_some() {
                trace_answered(traces, slot, 500);
            }
            s.handler_panicked(slot);
        }
    }
    true
}

/// What woke the connection.
enum Wake<R, W> {
    Read(R),
    Wrote(W),
    Streams,
    Shutdown,
    Timer,
}

/// Serves HTTP/2 on `io` until the connection ends. `input` holds bytes
/// already received, which may include the client's preface. `slot` is the
/// connection's place under `max_connections`, if it has one: it is marked
/// idle while no stream is open, so that the accept loop may close it.
///
/// Not an `async fn`, and `cfg` and `peer` are borrowed: an `async fn`
/// keeps its arguments twice (as received, and moved into its body), and
/// this future lives as long as the connection.
///
/// `parked`: `input` is what the connection parked with (a [`Rested`]), and it
/// goes on from there. Returns what it parks with if it does, which only a
/// connection with a `slot` does: the caller then puts it there.
#[allow(clippy::manual_async_fn)]
pub(crate) fn serve<'a, T: Transport, H: Handler>(
    io: &'a T,
    cfg: &'a Config,
    peer: &'a Option<SocketAddr>,
    handler: &'a H,
    mut input: Vec<u8>,
    parked: bool,
    slot: Option<&'a Slot>,
) -> impl Future<Output = Option<Parks>> + 'a {
    async move {
        let mut s = match slot.and_then(Slot::parking).filter(|_| parked) {
            Some(parking) => Session::resumed(cfg, *peer, parking.epoch(), mem::take(&mut input)),
            None => Session::new(cfg, *peer),
        };
        if !parked {
            s.start();
            if let Some(slot) = slot {
                slot.allow_idle();
            }

            // The client's preface, within the request timeout. (In a block,
            // or the deadline would take 16 bytes for as long as the connection
            // lives.)
            let preface_deadline = Instant::now() + cfg.request_timeout;
            while input.len() < PREFACE.len() {
                if !PREFACE.starts_with(&input) {
                    break;
                }
                let left = preface_deadline.saturating_duration_since(Instant::now());
                // On the heap, like the write below: over TLS this receive is
                // larger than any state of the loop that follows.
                match HeapFuture::with(move || giong::time::timeout(left, io.recv())).await {
                    Ok(Ok(chunk)) if !chunk.is_empty() => input.extend_from_slice(&chunk),
                    _ => return None,
                }
            }
            if !input.starts_with(PREFACE) {
                s.fail(protocol(
                    "the connection did not start with the HTTP/2 preface",
                ));
                let out = mem::take(&mut s.out);
                // On the heap: inline, this write would be kept beside every state
                // of the connection's future, as large as the largest of them.
                let _ = HeapFuture::with(move || {
                    giong::time::timeout(cfg.write_timeout, io.write_all(out))
                })
                .await;
                return None;
            }
            input.drain(..PREFACE.len());
        }

        let mut tasks: Vec<Option<HeapFuture<_>>> = Vec::new();
        let mut traces = Traces(0);
        // With `Server::spread_connections`. On the heap: without it, every
        // connection would be larger for it.
        let mut handlers = slot
            .filter(|_| cfg.spread)
            .and_then(Slot::spread)
            .map(|spread| Box::new(Handlers::new(spread)));
        let mut polls: Vec<usize> = Vec::new();
        // Handlers woken while handlers wait for the client to take responses.
        let mut parked: Vec<usize> = Vec::new();
        // Whether there is a write is asked of `as_pin_mut`, here and in the
        // client: `is_none` would borrow the future, which may hold a borrow
        // of itself.
        let mut recv = pin!(Some(io.recv()));
        let mut write = pin!(None);
        let mut write_stall: Option<Stall> = None;
        // The bytes of the write in flight that count against the budget for
        // responses (`Session::take_out`).
        let mut writing = 0;
        // One registration for the deadlines and the shutdown, armed from
        // one wait to the next: a deadline that moves later is noted in its
        // entry, where a `Sleep` reset left the wheel and joined it again.
        let mut alarm = Alarm::new();
        let mut shutting_down = false;
        // When the client last sent something, for the time to park (see
        // `rest_at`); `None` once that has come and the connection stayed.
        let mut heard = Some(turn_clock());
        // The stream need not be told that the connection is idle, or has
        // been since: only a TLS one has something to give back.
        let plain = TypeId::of::<T>() == TypeId::of::<TcpStream>();
        let mut told = plain;
        if false {
            // Names the type of the write future for `write`.
            write.set(Some(io.write_all(Vec::new())));
        }

        loop {
            // Frames received.
            if !input.is_empty() && !s.failed() && !s.paused() {
                let used = s.receive(&input, handler);
                input.drain(..used);
                if input.is_empty() && input.capacity() > 0 {
                    give_buffer(mem::take(&mut input));
                }
            }
            stop_handlers(&mut s, &mut tasks, &mut traces);
            // Handlers to start, each polled at once, so that its answer counts
            // against the budget for responses before the next one starts.
            // How many answered at once, and how many after they had waited.
            let (mut at_once, mut ended) = (0u32, 0u32);
            while let Some((slot, req)) = s.next_start() {
                if tasks.len() <= slot {
                    tasks.resize_with(slot + 1, || None);
                }
                if RequestTrace::is_on() {
                    start_trace(&mut traces, slot);
                }
                match catching(|| HeapFuture::with(move || handler.call(req))) {
                    Ok(task) => {
                        tasks[slot] = Some(task);
                        at_once += u32::from(poll_handler(&mut s, &mut tasks, &mut traces, slot));
                    }
                    Err(()) => {
                        if traces.is_some() {
                            trace_answered(&mut traces, slot, 500);
                        }
                        s.handler_panicked(slot);
                    }
                }
                s.service(slot);
                stop_handlers(&mut s, &mut tasks, &mut traces);
            }
            // Then the woken ones, unless handlers wait. A handler that sends a
            // streamed body piece by piece is woken as soon as its piece is
            // taken: it goes on in the same turn, for a few rounds, so that
            // its small pieces leave in one DATA frame and one write instead
            // of one each.
            let mut rounds = 0;
            loop {
                if !s.handlers_wait() {
                    polls.append(&mut parked);
                }
                polls.sort_unstable();
                polls.dedup();
                for slot in mem::take(&mut polls) {
                    if s.handlers_wait() {
                        parked.push(slot);
                    } else {
                        ended += u32::from(poll_handler(&mut s, &mut tasks, &mut traces, slot));
                    }
                    s.service(slot);
                    stop_handlers(&mut s, &mut tasks, &mut traces);
                }
                rounds += 1;
                if rounds >= ROUNDS_PER_TURN
                    || s.handlers_wait()
                    || s.failed()
                    || !s.wakers.drain(&mut polls)
                {
                    break;
                }
            }
            s.fill();
            stop_handlers(&mut s, &mut tasks, &mut traces);
            if let Some(handlers) = &mut handlers {
                handlers.count(tasks.iter().flatten().count(), ended);
                let answered = at_once + ended;
                if answered != 0 && s.can_leave() && handlers.closes(answered, ended) {
                    s.ask_to_leave();
                }
            }

            let writes = write.as_mut().as_pin_mut().is_some();
            let gathers = s.gathers(writes);
            if !writes && !gathers && !s.out.is_empty() {
                let (out, counted) = s.take_out();
                writing = counted;
                write.set(Some(io.write_all(out)));
                write_stall = Some(Stall::new(turn_clock(), cfg.write_timeout));
            }
            if s.finished() && write.as_mut().as_pin_mut().is_none() {
                break;
            }
            let idle = write.as_mut().as_pin_mut().is_none() && s.open_streams() == 0;
            if idle {
                // Idle: hand the buffers back, and the memory for streams once
                // the session has (see `release_streams`).
                s.release();
                if !s.keeps_streams() && tasks.capacity() > 0 {
                    tasks = Vec::new();
                    traces.clear();
                }
            }
            if let Some(slot) = slot {
                slot.set_idle(idle);
                if s.open_streams() > 0 {
                    slot.serves();
                }
            }

            // Streams woken while the others were polled, or whose producers
            // may have more for the next write: let the rest of the worker run
            // first, then poll them. The wait below is gone through
            // all the same, without waiting: a handler that is woken each time
            // it is polled must not hold up the write, the frames received,
            // the timers and the shutdown.
            let busy = s.wakers.drain(&mut polls) || gathers;
            if busy {
                giong::yield_now().await;
            } else if (!parked.is_empty() || s.starts_waiting()) && !s.handlers_wait() {
                // The client took enough of the responses meanwhile.
                continue;
            }

            // Streams may be open and quiet for minutes, as an event stream
            // is: nothing to send keeps no buffer meanwhile.
            if !busy && s.out.is_empty() && s.out.capacity() > 0 {
                give_buffer(mem::take(&mut s.out));
            }

            let rest = rest_at(&s, idle, heard, told);
            let look = write_stall.as_ref().map(Stall::look_at);
            let deadline = [s.next_deadline(), look, rest]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or_else(|| turn_clock() + Duration::from_secs(3600));
            let reading = !s.failed() && !s.paused() && !s.finished();
            let mut woke = poll_fn(|cx| {
                if let Some(w) = write.as_mut().as_pin_mut() {
                    if let Poll::Ready(done) = w.poll(cx) {
                        return Poll::Ready(Wake::Wrote(done));
                    }
                }
                if reading {
                    if let Some(r) = recv.as_mut().as_pin_mut() {
                        if let Poll::Ready(got) = r.poll(cx) {
                            return Poll::Ready(Wake::Read(got));
                        }
                    }
                }
                if !busy && s.wakers.take(cx.waker(), &mut polls) {
                    return Poll::Ready(Wake::Streams);
                }
                let rang = if shutting_down {
                    alarm.poll_deadline(deadline, cx)
                } else if rest == Some(deadline) {
                    // Parked together with others: on a worker with little to
                    // do, waking up for each took more CPU than the parks.
                    alarm.poll_until_about(deadline, cx)
                } else {
                    alarm.poll_until(deadline, cx)
                };
                match rang {
                    Poll::Ready(Rang::Shutdown) => Poll::Ready(Wake::Shutdown),
                    Poll::Ready(Rang::Deadline) => Poll::Ready(Wake::Timer),
                    Poll::Pending if busy => Poll::Ready(Wake::Streams),
                    Poll::Pending => Poll::Pending,
                }
            })
            .await;
            if matches!(woke, Wake::Timer) {
                let now = Instant::now();
                if let Some(stall) = write_stall.as_mut().filter(|s| s.look_at() <= now) {
                    if stall.given_up(now, cfg.write_timeout, io.taken()) {
                        // The client does not read.
                        return None;
                    }
                }
                s.on_timer(now);
                let idle = write.as_mut().as_pin_mut().is_none() && s.open_streams() == 0;
                if rest_at(&s, idle, heard, told).is_some_and(|at| at <= now) {
                    if !told {
                        told = true;
                        io.idle();
                    }
                    if rest_at(&s, idle, heard, told).is_some_and(|at| at <= now) {
                        heard = None;
                        let slot = slot.filter(|_| input.is_empty());
                        match went_idle::<T, _>(&s, slot, recv.as_mut()) {
                            Rest::Stays => {}
                            Rest::Received(got) => woke = Wake::Read(got),
                            Rest::Parks(parks) => return Some(parks),
                        }
                    }
                }
            }
            match woke {
                Wake::Wrote((Ok(()), mut buf)) => {
                    write.set(None);
                    s.wrote(mem::take(&mut writing));
                    write_stall = None;
                    buf.clear();
                    if s.out.is_empty() {
                        give_buffer(mem::replace(&mut s.out, buf));
                    } else {
                        give_buffer(buf);
                    }
                }
                Wake::Wrote((Err(_), _)) => return None,
                Wake::Read(Ok(chunk)) if !chunk.is_empty() => {
                    heard = Some(turn_clock());
                    told = plain;
                    if input.is_empty() && !s.failed() && !s.paused() {
                        // Frames straight from the received buffer; only a
                        // partial frame at its end is copied.
                        let used = s.receive(&chunk, handler);
                        if used < chunk.len() {
                            if input.capacity() == 0 {
                                input = take_buffer();
                            }
                            input.extend_from_slice(&chunk[used..]);
                        }
                    } else {
                        if input.capacity() == 0 {
                            input = take_buffer();
                        }
                        input.extend_from_slice(&chunk);
                    }
                    drop(chunk);
                    recv.set(Some(io.recv()));
                }
                // The client closed its side: answer what was asked.
                Wake::Read(Ok(_)) => {
                    recv.set(None);
                    s.on_eof();
                }
                // The connection broke.
                Wake::Read(Err(_)) => return None,
                Wake::Streams => {}
                Wake::Shutdown => {
                    shutting_down = true;
                    s.go_away();
                }
                // Handled above.
                Wake::Timer => {}
            }
        }

        // Every stream is finished, or the connection failed: the GOAWAY is
        // out. Close our side, and read what is still on its way for a moment
        // so that the client does not get a reset instead of the GOAWAY.
        drop(tasks);
        drop(handlers);
        recv.set(None);
        // On the heap, like the preface's receive: once per connection, and
        // inline its states would be kept beside every state of the loop.
        HeapFuture::with(move || close_and_linger(io, cfg.write_timeout)).await;
        None
    }
}

/// When an idle connection parks, or at least gives its TLS record keys back:
/// `park_after` into its idle spell, or after the last frame `heard` in it
/// (a PING brings a parked connection back); a patient one later, but its
/// stream is `told` at the same time as any. Worked out where it is needed
/// rather than kept across the loop's await, so that the connection's
/// future, which lives as long as the connection, does not grow for it.
#[inline(always)]
fn rest_at(s: &Session, idle: bool, heard: Option<Instant>, told: bool) -> Option<Instant> {
    let after = s.cfg.park_after;
    let heard = heard.filter(|_| idle && !after.is_zero())?;
    let mut at = heard.max(s.idle_since) + after;
    if s.patient && told {
        at += after.saturating_mul(PATIENT_PARK - 1);
    }
    Some(at)
}

/// What became of an idle connection at its time to park.
enum Rest<C> {
    /// It waits on in its task.
    Stays,
    /// It received something just then.
    Received(std::io::Result<C>),
    Parks(Parks),
}

/// An idle connection's time to park has come: it parks if its accept loop has a
/// place for it and its session is at rest (see [`Session::rest`]): its
/// receive is polled once more, with the waker of that place. Out of line,
/// so that the loop keeps no room for it.
#[cold]
#[inline(never)]
fn went_idle<T: Transport, F: Future<Output = std::io::Result<T::Chunk>>>(
    s: &Session,
    slot: Option<&Slot>,
    recv: Pin<&mut Option<F>>,
) -> Rest<T::Chunk> {
    let parking = slot
        .and_then(Slot::parking)
        .filter(|p| p.holds(TypeId::of::<T>()));
    let (Some(parking), Some(recv)) = (parking, recv.as_pin_mut()) else {
        return Rest::Stays;
    };
    let deadline = s.idle_since + s.cfg.idle_timeout;
    let Some(rested) = s.rest(parking.epoch()) else {
        return Rest::Stays;
    };
    let (reserved, waker) = parking.reserve(deadline);
    match recv.poll(&mut Context::from_waker(&waker)) {
        Poll::Pending => Rest::Parks((reserved, rested)),
        Poll::Ready(got) => {
            parking.unreserve(reserved);
            give_buffer(rested.0.into_inner());
            Rest::Received(got)
        }
    }
}

/// Closes our side of the connection, and reads what is still on its way
/// for a moment.
async fn close_and_linger<T: Transport>(io: &T, write_timeout: Duration) {
    let _ = giong::time::timeout(write_timeout, io.close_write()).await;
    let deadline = Instant::now() + ERROR_LINGER;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match giong::time::timeout(left, io.recv()).await {
            Ok(Ok(chunk)) if !chunk.is_empty() => {}
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client whose connection takes a write a byte at a time.
    struct Slow {
        sends: RefCell<VecDeque<Vec<u8>>>,
        written: RefCell<Vec<u8>>,
    }

    impl Transport for Slow {
        type Chunk = Vec<u8>;

        async fn recv(&self) -> std::io::Result<Vec<u8>> {
            giong::yield_now().await;
            Ok(self.sends.borrow_mut().pop_front().unwrap_or_default())
        }

        /// Holds a borrow of itself where it waits, as that of a TLS stream
        /// does.
        async fn write_all(&self, buf: Vec<u8>) -> (std::io::Result<()>, Vec<u8>) {
            let mut taken = 0;
            let count = &mut taken;
            while let Some(byte) = buf.get(*count) {
                self.written.borrow_mut().push(*byte);
                giong::yield_now().await;
                *count += 1;
            }
            (Ok(()), buf)
        }

        async fn close_write(&self) {}
    }

    /// Nobody may look at such a write but whoever polls it, not even to ask
    /// whether there is one. Only Miri reports it (`scripts/check.sh miri
    /// crates`).
    #[test]
    fn a_write_under_way_is_not_borrowed() {
        let mut first = PREFACE.to_vec();
        for flags in [0, 1] {
            first.extend_from_slice(&[0, 0, 0, 4, flags, 0, 0, 0, 0]);
        }
        let get = |id| vec![0, 0, 6, 1, 5, 0, 0, 0, id, 0x82, 0x86, 0x84, 0x01, 1, b't'];
        let io = Slow {
            sends: RefCell::new([first, get(1), get(3)].into()),
            written: RefCell::default(),
        };
        let cfg = crate::Server::new().cfg;
        let handler = |_: Request| async { Response::new(204) };
        giong::block_on(serve(&io, &cfg, &None, &handler, Vec::new(), false, None));
        let written = io.written.borrow();
        let (mut at, mut answered) = (0, Vec::new());
        while let Some(&[a, b, c, kind, _, _, _, _, id]) = written.get(at..at + 9) {
            if kind == 1 {
                answered.push(id);
            }
            at += 9 + u32::from_be_bytes([0, a, b, c]) as usize;
        }
        assert_eq!(answered, [1, 3]);
    }

    #[test]
    fn a_session_parks_only_at_rest_and_goes_on_as_it_was() {
        let mut cfg = crate::Server::new().cfg;
        cfg.park_after = Duration::from_secs(3600);
        let epoch = Instant::now();
        // An idle session, no number of which is a new one's.
        let quiet = || {
            let mut s = Session::new(&cfg, None);
            s.settings_seen = true;
            s.settings_acked = true;
            s.peer_window = i64::from(i32::MAX);
            s.peer_frame = frame::MAX_FRAME_SIZE_LIMIT as usize;
            s.conn_send = 0;
            s.conn_recv = 12_345;
            s.conn_unacked = 678;
            s.last_id = u32::MAX >> 1;
            s.window_credit = 9;
            s.first_window = FirstWindow::Closed;
            s.idle_since = epoch + Duration::from_micros(1_234_567);
            s.closed.extend([(3, false), (5, true), (9, true)]);
            s
        };
        let mut before = quiet();
        let field = |s: &mut Session| {
            let mut block = Vec::new();
            s.encoder.begin(&mut block);
            s.encoder
                .field(b"x-name", b"a value", Index::Yes, &mut block);
            block
        };
        let whole = field(&mut before);
        let rested = before.rest(epoch).expect("at rest");
        let mut after = Session::resumed(&cfg, None, epoch, rested.0.into_inner());
        assert!(after.settings_seen && after.settings_acked);
        assert_eq!(after.peer_window, before.peer_window);
        assert_eq!(after.peer_frame, before.peer_frame);
        assert_eq!(after.conn_send, before.conn_send);
        assert_eq!(after.conn_recv, before.conn_recv);
        assert_eq!(after.conn_unacked, before.conn_unacked);
        assert_eq!(after.last_id, before.last_id);
        assert_eq!(after.window_credit, before.window_credit);
        assert_eq!(after.first_window, before.first_window);
        assert_eq!(after.idle_since, before.idle_since);
        assert_eq!(after.closed, [(5, true), (9, true)]);
        // The answers' header table: a field sent before is a number now.
        assert!(whole.len() > 1 && field(&mut after).len() == 1);
        // It was parked for no time: the next park waits for longer. After
        // one that was worth it, it does not.
        assert!(!before.patient && after.patient);
        let rested = after.rest(epoch).expect("at rest");
        let mut short = crate::Server::new().cfg;
        short.park_after = Duration::from_nanos(1);
        std::thread::sleep(short.park_after * BACK_SOON);
        let rested = rested.0.into_inner();
        assert!(!Session::resumed(&short, None, epoch, rested).patient);

        // Whatever is not kept holds it back. The limits on resets and on
        // frames that do no work above all: a client that waits for its
        // connection to park would have them whole again.
        type Busy = (&'static str, fn(&mut Session));
        let busy: [Busy; 11] = [
            ("SETTINGS to come", |s| s.settings_seen = false),
            ("SETTINGS not acknowledged", |s| s.settings_acked = false),
            ("a new first window not acknowledged", |s| {
                s.first_window = FirstWindow::Closing;
            }),
            ("resets", |s| assert!(s.resets.take())),
            ("frames without work", |s| assert!(s.cheap.take())),
            ("a frame to send", |s| s.out.push(0)),
            ("a stream", |s| {
                let _ = s.open(11, true, None, false);
            }),
            ("closing", |s| s.goaway = Some(0)),
            ("a client asked to leave", |s| s.leaving = true),
            ("the client's side closed", |s| s.peer_closed = true),
            ("failed", |s| s.failed = true),
        ];
        for (what, change) in busy {
            let mut s = quiet();
            change(&mut s);
            assert!(s.rest(epoch).is_none(), "parks with {what}");
        }
        // Earned back, they are as good as new.
        let mut s = quiet();
        assert!(s.resets.take() && s.cheap.take());
        let ago = |last: Instant| last.checked_sub(Duration::from_secs(1));
        if let (Some(resets), Some(cheap)) = (ago(s.resets.last), ago(s.cheap.last)) {
            (s.resets.last, s.cheap.last) = (resets, cheap);
            assert!(s.rest(epoch).is_some());
        }
    }

    /// The client is asked to leave ahead of the answers that wait to be
    /// sent, and not before it has our SETTINGS.
    #[test]
    fn a_client_is_asked_to_leave_before_what_waits() {
        let cfg = crate::Server::new().cfg;
        let mut s = Session::new(&cfg, None);
        assert!(!s.can_leave());
        s.settings_acked = true;
        s.out = vec![0, 0, 0, frame::DATA, 1, 0, 0, 0, 1];
        assert!(s.can_leave());
        s.ask_to_leave();
        assert!(!s.can_leave());
        assert_eq!(Head::parse(&s.out).kind, frame::GOAWAY);
    }

    /// The most a client can have us keep of its connection: both header
    /// tables full of the shortest fields or of one long one, and every
    /// closed stream one we reset.
    #[test]
    fn what_a_session_parks_with_is_bounded() {
        let cfg = crate::Server::new().cfg;
        let epoch = Instant::now();
        for value in [0, 1, 100, 4000] {
            let mut s = Session::new(&cfg, None);
            (s.settings_seen, s.settings_acked) = (true, true);
            s.closed
                .extend((0..CLOSED_MEMORY as u32).map(|n| (2 * n + 1, true)));
            for n in 0..200 {
                let (name, value) = (format!("x{n}"), vec![b'v'; value]);
                let mut block = Vec::new();
                s.encoder.begin(&mut block);
                let name = name.as_bytes();
                s.encoder.field(name, &value, Index::Yes, &mut block);
                s.decoder.decode(&block, |_, _| {}).expect("a block");
            }
            let rested = s.rest(epoch).expect("at rest").0.into_inner();
            let most = 2 * TABLE_SIZE + 4 * CLOSED_MEMORY + 100;
            assert!(rested.len() < most, "{} bytes", rested.len());
            const { assert!(2 * TABLE_SIZE + 4 * CLOSED_MEMORY + 100 < Record::MOST) };
        }
    }

    /// A body whose length was announced is received into room for all of it;
    /// a client that announces much on many streams and sends little gets
    /// room for some of that.
    #[test]
    fn room_for_announced_bodies_is_bounded() {
        let cfg = crate::Server::new().cfg;
        let mut s = Session::new(&cfg, None);
        s.settings_seen = true;
        let handler = |_: Request| async { crate::Response::new(200) };
        let mut encoder = Encoder::new();
        let head = |kind, flags, stream, payload: &[u8]| Head {
            len: payload.len(),
            kind,
            flags,
            stream,
        };
        let mut post = |s: &mut Session, id: u32, data: &[u8]| {
            let mut block = Vec::new();
            encoder.begin(&mut block);
            for (name, value) in [
                (":method", "POST"),
                (":scheme", "http"),
                (":path", "/"),
                (":authority", "a"),
                ("content-length", "1000000"),
            ] {
                encoder.field(name.as_bytes(), value.as_bytes(), Index::No, &mut block);
            }
            let headers = head(frame::HEADERS, frame::END_HEADERS, id, &block);
            s.frame(headers, &block, &handler).unwrap();
            s.frame(head(frame::DATA, 0, id, data), data, &handler)
                .unwrap();
        };
        let rooms = |s: &Session| -> Vec<usize> {
            let room = |st: &Stream| match &st.recv {
                Recv::Buffer(req) => req.buf.capacity(),
                _ => panic!("not received whole"),
            };
            s.streams.iter().flatten().map(room).collect()
        };
        post(&mut s, 1, &[1; 16_000]);
        let whole = rooms(&s)[0];
        assert!((1_000_000..1_010_000).contains(&whole), "{whole}");
        let more = [2; 16_000];
        let data = head(frame::DATA, 0, 1, &more);
        s.frame(data, &more, &handler).unwrap();
        assert_eq!(rooms(&s), [whole]);

        for id in (3..200).step_by(2) {
            post(&mut s, id, &[1; 9_000]);
        }
        let all: usize = rooms(&s).iter().sum();
        assert_eq!(rooms(&s).len(), 100);
        assert!(all < ROOM_AHEAD + 100 * 2 * 20_000, "{all}");
    }

    /// A connection whose bodies used up its window opens its streams without
    /// one, and with one again some time after the bodies have arrived.
    #[test]
    fn a_tight_connection_loosens_when_the_bodies_are_gone() {
        let cfg = crate::Server::new().cfg;
        let mut s = Session::new(&cfg, None);
        let ack = Head {
            len: 0,
            kind: frame::SETTINGS,
            flags: frame::ACK,
            stream: 0,
        };
        s.on_settings(ack, &[]).unwrap();
        let first = s.open(1, false, None, false);
        s.tighten();
        // The client counts without the first window from its acknowledgement
        // on, for the streams it has open too; and it owes us that.
        assert_eq!(s.first_window.size(), STREAM_WINDOW);
        assert_eq!(s.next_deadline(), Some(s.look_at));
        s.on_settings(ack, &[]).unwrap();
        assert_eq!(s.first_window.size(), 0);
        let st = s.streams[first].as_ref().unwrap();
        assert_eq!((st.recv_window, st.unacked), (0, STREAM_WINDOW));
        // Not at once, and not beside a body that still arrives.
        s.remove(first, Failure::Abandoned, false);
        let second = s.open(3, false, None, false);
        assert_eq!(s.first_window.size(), 0);
        s.look_at = Instant::now();
        s.open(5, true, None, false);
        assert_eq!(s.first_window.size(), 0);
        s.remove(second, Failure::Abandoned, false);
        s.out.clear();
        s.open(7, false, None, false);
        assert_eq!(s.first_window.size(), STREAM_WINDOW);
        assert_eq!(Head::parse(&s.out).kind, frame::SETTINGS);
        // Its acknowledgement is not taken for that of the next change.
        assert_eq!(s.first_window, FirstWindow::Opening);
        s.on_settings(ack, &[]).unwrap();
        assert_eq!(s.first_window, FirstWindow::Open);
    }

    #[test]
    fn stream_memory_is_kept_while_requests_follow_and_released_when_idle() {
        let cfg = crate::Server::new().cfg;
        let mut s = Session::new(&cfg, None);
        s.settings_acked = true;
        // One request, then idle: given back at once.
        let slot = s.open(1, true, None, false);
        s.remove(slot, Failure::Abandoned, false);
        while s.pop_event().is_some() {}
        s.release();
        assert!(!s.keeps_streams());
        assert_eq!(s.next_deadline(), Some(s.idle_since + s.cfg.idle_timeout));
        // Another soon after: from now on the memory is kept.
        let slot = s.open(3, true, None, false);
        s.remove(slot, Failure::Abandoned, false);
        while s.pop_event().is_some() {}
        s.release();
        let idle = s.idle_since;
        // The next request reuses the slot: nothing is allocated for it.
        assert!(s.keeps_streams());
        assert_eq!(s.next_deadline(), Some(idle + KEEP_STREAMS));
        let streams = s.streams.as_ptr();
        let slot = s.open(5, true, None, false);
        assert_eq!(s.streams.as_ptr(), streams);
        s.remove(slot, Failure::Abandoned, false);
        while s.pop_event().is_some() {}
        let idle = s.idle_since;
        s.on_timer(idle + KEEP_STREAMS / 2);
        assert!(s.keeps_streams());
        // Idle long enough: given back, and no wake-up is due for it.
        s.on_timer(idle + KEEP_STREAMS);
        assert!(!s.keeps_streams());
        assert_eq!(s.streams.capacity(), 0);
        assert_eq!(s.next_deadline(), Some(idle + s.cfg.idle_timeout));
        // A request after a long pause is a first request again.
        s.idle_since -= KEEP_STREAMS;
        let slot = s.open(7, true, None, false);
        s.remove(slot, Failure::Abandoned, false);
        while s.pop_event().is_some() {}
        s.release();
        assert!(!s.keeps_streams());
    }

    #[test]
    fn a_client_that_never_acknowledges_our_settings_is_cut_off() {
        let cfg = crate::Server::new().cfg;
        let mut s = Session::new(&cfg, None);
        let deadline = s.look_at;
        assert_eq!(s.next_deadline(), Some(deadline));
        s.on_timer(deadline - Duration::from_millis(1));
        assert!(!s.failed());
        s.on_timer(deadline);
        assert!(s.failed());
        // The GOAWAY says why.
        let mut out = &s.out[..];
        let mut code = None;
        while out.len() >= frame::HEAD_LEN {
            let head = Head::parse(out);
            let payload = &out[frame::HEAD_LEN..frame::HEAD_LEN + head.len];
            if head.kind == frame::GOAWAY {
                code = Some(frame::read_u32(&payload[4..8]));
            }
            out = &out[frame::HEAD_LEN + head.len..];
        }
        assert_eq!(code, Some(Reason::SettingsTimeout as u32));

        // Acknowledged in time: no such deadline any more.
        let cfg = crate::Server::new().cfg;
        let mut s = Session::new(&cfg, None);
        s.on_settings(
            Head::parse(&[0, 0, 0, frame::SETTINGS, frame::ACK, 0, 0, 0, 0]),
            &[],
        )
        .unwrap();
        assert!(s.settings_acked);
        assert_ne!(s.next_deadline(), Some(s.look_at));
    }

    /// A client that closed its side can acknowledge nothing: its request is
    /// answered however long that takes, with a look now and then whether it
    /// is still there.
    #[test]
    fn a_client_that_closed_its_side_owes_no_acknowledgement() {
        let cfg = crate::Server::new().cfg;
        let mut s = Session::new(&cfg, None);
        let slot = s.open(1, true, None, false);
        s.on_eof();
        let (closed, late) = (s.look_at, Instant::now() + 2 * SETTINGS_ACK_TIMEOUT);
        assert!(!s.settings_acked && s.next_deadline() == Some(closed));
        s.out.clear();
        s.on_timer(closed.max(late));
        assert!(!s.failed());
        assert_eq!(s.out[3], frame::PING);
        assert_eq!(s.look_at, closed.max(late) + s.probe_after());
        s.remove(slot, Failure::Abandoned, false);
        assert_ne!(s.next_deadline(), Some(s.look_at), "nothing to look for");
    }

    #[test]
    fn the_handler_queue_is_given_back_after_one_burst_and_kept_while_bursts_follow() {
        let cfg = crate::Server::new().cfg;
        let mut s = Session::new(&cfg, None);
        let req = || Request::from_bytes(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n").expect("a request");
        let burst = |s: &mut Session| {
            for slot in 0..8 {
                s.push_start(slot, req());
            }
            assert!(s.starts.capacity() > 4);
            while s.next_start().is_some() {}
        };
        // One burst, as from a client opening several long requests at
        // once: the queue is given back as soon as it is empty.
        burst(&mut s);
        assert_eq!(s.starts.capacity(), 0);
        // Bursts keep coming: kept, so the next one allocates nothing.
        burst(&mut s);
        let kept = s.starts.capacity();
        assert!(kept > 4);
        burst(&mut s);
        assert_eq!(s.starts.capacity(), kept);
        // Given back with the memory for streams, and the next burst is a
        // first one again.
        let slot = s.open(1, true, None, false);
        s.remove(slot, Failure::Abandoned, false);
        while s.pop_event().is_some() {}
        s.release();
        assert_eq!(s.starts.capacity(), 0);
        burst(&mut s);
        assert_eq!(s.starts.capacity(), 0);
    }

    #[test]
    fn content_lengths_are_written_in_decimal() {
        let mut buf = [0; 20];
        for n in [0, 7, 10, 1234, 4096, usize::MAX] {
            assert_eq!(itoa(n, &mut buf), n.to_string().as_bytes());
        }
    }
}
