//! The client side of an HTTP/3 connection (RFC 9114) on giong-quic.
//!
//! A request is one bidirectional stream: the client writes the head and
//! the body and ends its side, and reads the response from the other
//! meanwhile.
//! Nothing is shared between requests but the connection, so a slow
//! response holds back no other, and QUIC's flow control bounds what the
//! server can make the client hold for each of them.
//!
//! One task reads what the server opens: its control stream (SETTINGS,
//! then GOAWAY when it wants no more requests) and its QPACK streams. By
//! default the client allows no dynamic table, so those have nothing to
//! say; with `ClientBuilder::qpack_table_size` the server's encoder stream
//! fills one, a response that refers to insertions not received yet waits
//! for them, and the client's decoder stream (`qpack_conn::Decoder`)
//! acknowledges what was decoded. A server that breaks the protocol there
//! or on a response has the connection closed with the error code RFC 9114
//! or RFC 9204 names.

use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::io;
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::task::{ready, Context, Poll, Waker};
use std::time::Duration;

use giong::JoinHandle;
use giong_quic::{RecvStream, SendStream};

use super::h2::{check_field, Decoded, Request, ResponseHead, StreamError};
use crate::body::{Next, StreamBody};
use crate::h2::hpack::Index;
use crate::h3::frame::{self, kind, Code, Header, Need, On, Settings, StreamType};
use crate::h3::qpack::{self, Encoder};
use crate::h3::qpack_conn::Decoder;
use crate::trailers::Trailers;

/// The largest SETTINGS frame read. HTTP/3 defines three settings.
const MAX_SETTINGS_FRAME: u64 = 4 * 1024;

/// Frames of unknown types a server may send on its control stream, a
/// second.
const MAX_UNKNOWN_FRAMES: u32 = 1024;

/// Bytes of a body held in memory given to its stream at a time.
const BODY_PIECE: usize = 64 * 1024;

/// How long a server may give no sign while it owes one: take nothing of a
/// body whose request it has answered whole, or not answer a request whose
/// body it stopped with an error.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

/// A connection on which more bytes than this went out in [`PATIENCE`] is
/// busy. The probes and acknowledgments of a quiet one are less.
const BUSY: u64 = 4 * 1024;

/// How many times [`PATIENCE`] a server that has answered may take nothing
/// of a body in all, while the connection is busy.
const MAX_WAITS: u32 = if cfg!(test) { 4 } else { 12 };

/// Informational (1xx) responses accepted before the final one, as over
/// HTTP/1.1 and HTTP/2.
const MAX_INFORMATIONAL: u32 = 32;

/// What the connection's streams and its task share.
struct State {
    /// Why the connection carries no more requests, once it does not.
    closed: RefCell<Option<String>>,
    /// The first request stream the server said it will not handle.
    goaway: Cell<Option<u64>>,
    /// Which of the server's critical streams exist: control (1), QPACK
    /// encoder (2), QPACK decoder (4).
    critical: Cell<u8>,
    /// The client's control stream stays open for as long as the
    /// connection: closing it is a connection error (section 6.2.1).
    control: RefCell<Option<SendStream>>,
    /// The decoder of the server's field sections, when the client allows
    /// the server a dynamic table (`ClientBuilder::qpack_table_size`).
    qpack: Option<Decoder>,
    /// What became of the early data, for the decoder.
    early_data: RefCell<EarlyData>,
}

/// What became of the early data a connection began with.
enum EarlyData {
    /// Not known yet. The requests given up meanwhile are told to the
    /// server's encoder once it is known that the server saw them.
    Sent(Vec<u64>),
    /// The server took it, or there was none.
    Taken,
    /// The server refused it: it never saw the streams opened in it, and new
    /// ones have their numbers.
    Refused,
}

impl State {
    /// Stream `id` is given up, with a field section of the server's on its
    /// way perhaps, or read and not decoded: with a dynamic table, its
    /// encoder is told not to wait for an acknowledgment (RFC 9204, section
    /// 4.4.2). `early`: the stream was opened in early data.
    fn unread(&self, id: u64, early: bool) {
        let Some(decoder) = &self.qpack else {
            return;
        };
        if early {
            match &mut *self.early_data.borrow_mut() {
                EarlyData::Sent(given_up) => return given_up.push(id),
                EarlyData::Refused => return,
                EarlyData::Taken => {}
            }
        }
        decoder.cancel(id);
    }

    /// Writes our decoder stream, from the end of the handshake on: one
    /// opened in early data would go with it if the server refused it.
    async fn write_decoder(&self, quic: &giong_quic::Connection) {
        let Some(decoder) = &self.qpack else {
            return;
        };
        if matches!(*self.early_data.borrow(), EarlyData::Sent(_)) {
            let Ok(taken) = quic.handshake().await else {
                return;
            };
            let known = if taken {
                EarlyData::Taken
            } else {
                EarlyData::Refused
            };
            if let (EarlyData::Sent(given_up), true) = (self.early_data.replace(known), taken) {
                given_up.into_iter().for_each(|id| decoder.cancel(id));
            }
        }
        decoder.write(quic).await;
    }

    /// Nothing more is decoded: requests waiting for insertions stop.
    fn end_qpack(&self) {
        if let Some(decoder) = &self.qpack {
            decoder.end();
        }
    }

    /// Closes the connection for an error of the server's, once.
    fn fail(&self, quic: &giong_quic::Connection, error: frame::Error) {
        let mut closed = self.closed.borrow_mut();
        if closed.is_none() {
            *closed = Some(format!("the server broke HTTP/3: {error}"));
            quic.close(error.code as u32, error.what.as_bytes());
        }
        drop(closed);
        self.end_qpack();
    }

    /// Notes that the connection is gone.
    fn lost(&self, why: &io::Error) {
        let mut closed = self.closed.borrow_mut();
        if closed.is_none() {
            *closed = Some(why.to_string());
        }
        drop(closed);
        self.end_qpack();
    }
}

struct Shared {
    quic: Rc<giong_quic::Connection>,
    state: Rc<State>,
    max_head_size: usize,
    /// The connection began in 0-RTT data and its handshake may not be
    /// over yet: a request that must not go out early waits for it before
    /// it opens its stream (see `open`).
    early: Cell<bool>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        // The last request is over and the client let the connection go.
        self.quic.close(Code::NoError as u32, b"");
        self.state.end_qpack();
    }
}

/// A connection, shared by the requests on it. Cloning gives another
/// handle to the same connection, which closes when the last one is
/// dropped.
#[derive(Clone)]
pub(crate) struct Connection {
    shared: Rc<Shared>,
}

impl Connection {
    /// Speaks HTTP/3 on a QUIC connection just made: opens the control
    /// stream with the client's settings and starts reading the server's.
    /// `qpack_table_size` is the dynamic table the server may fill for its
    /// field sections, 0 for none.
    pub(crate) async fn start(
        quic: giong_quic::Connection,
        max_head_size: usize,
        qpack_table_size: u32,
    ) -> io::Result<Self> {
        let quic = Rc::new(quic);
        let control = open_control(&quic, max_head_size, qpack_table_size).await?;
        let early = control.is_early();
        let state = Rc::new(State {
            closed: RefCell::new(None),
            goaway: Cell::new(None),
            critical: Cell::new(0),
            control: RefCell::new(Some(control)),
            qpack: (qpack_table_size > 0).then(|| Decoder::new(qpack_table_size)),
            early_data: RefCell::new(if early {
                EarlyData::Sent(Vec::new())
            } else {
                EarlyData::Taken
            }),
        });
        drop(giong::spawn(server_streams(quic.clone(), state.clone())));
        if state.qpack.is_some() {
            let (quic, state) = (quic.clone(), state.clone());
            drop(giong::spawn(
                async move { state.write_decoder(&quic).await },
            ));
        }
        if early {
            drop(giong::spawn(settle(
                quic.clone(),
                state.clone(),
                max_head_size,
                qpack_table_size,
            )));
        }
        Ok(Self {
            shared: Rc::new(Shared {
                quic,
                state,
                max_head_size,
                early: Cell::new(early),
            }),
        })
    }

    /// Waits for the end of the QUIC handshake, after which nothing more
    /// goes out in 0-RTT data. Cancel safe: it only waits.
    pub(crate) async fn handshake(&self) {
        let shared = &self.shared;
        if let Err(e) = shared.quic.handshake().await {
            shared.state.lost(&e);
        }
    }

    /// The address it goes to.
    pub(crate) fn peer_addr(&self) -> std::net::SocketAddr {
        self.shared.quic.remote_addr()
    }

    /// Whether a new request may go on this connection.
    pub(crate) fn is_open(&self) -> bool {
        let state = &self.shared.state;
        state.closed.borrow().is_none() && state.goaway.get().is_none()
    }

    /// Closes it, as a server or silence would.
    #[cfg(test)]
    pub(super) fn close(&self) {
        self.shared.quic.close(Code::NoError as u32, b"");
    }

    /// Sends `req` on a stream of its own, waiting while the server allows
    /// no more streams, and waits for the head of the response. `Refused`
    /// means nothing of it was processed.
    pub(crate) async fn send(&self, req: &Request<'_>) -> Result<Stream, StreamError> {
        if let Some(body) = req.body.filter(|body| !body.is_empty()) {
            return self.send_whole(req, body).await;
        }
        let (mut stream, mut cancel) = self.open(req, false).await?;
        write_head(&mut stream, &mut cancel, req).await?;
        let send = cancel.0.as_mut().expect("held until finished");
        match send.finish() {
            Ok(()) => {}
            Err(e) if giong_quic::reset_code(&e) == Some(Code::NoError as u64) => {}
            Err(e) => {
                send.reset(Code::RequestCancelled as u32);
                return Err(stream.failed(e));
            }
        }
        // Finished: nothing to cancel.
        drop(cancel.0.take());
        stream.response().await?;
        Ok(stream)
    }

    /// Sends `req` with `body`, which is held in memory, and reads the
    /// response meanwhile: a server that answers while it reads (an echo)
    /// takes no more of the body once the client's window is full of the
    /// answer. A small body goes out in one write with the head. What is
    /// left of a large one when the head of the response is there is copied
    /// for a task of its own, which the end of the response waits for (see
    /// [`Stream::read`]).
    async fn send_whole(&self, req: &Request<'_>, body: &[u8]) -> Result<Stream, StreamError> {
        let (mut stream, cancel) = self.open(req, false).await?;
        let abandon = Abandon::of(&mut stream);
        let (first, mut rest) = body.split_at(body.len().min(BODY_PIECE));
        let mut out = head(req, Some(body.len()), first.len());
        out.extend_from_slice(first);
        // Owns what it writes: the task below may have to go on with it.
        let mut write = Box::pin(write_piece(abandon.clone(), cancel, out, rest.is_empty()));
        let writing = stream
            .response_during(|cx| loop {
                let Some(cancel) = ready!(write.as_mut().poll(cx))? else {
                    return Poll::Ready(Ok(()));
                };
                let (piece, left) = rest.split_at(rest.len().min(BODY_PIECE));
                rest = left;
                let (abandon, piece) = (abandon.clone(), piece.to_vec());
                write.set(write_piece(abandon, cancel, piece, left.is_empty()));
            })
            .await?;
        if writing {
            let rest = rest.to_vec();
            stream.upload = Some(self.go_on(abandon.clone(), async move {
                if let Ok(Some(cancel)) = write.await {
                    let _ = write_piece(abandon, cancel, rest, true).await;
                }
            }));
        }
        Ok(stream)
    }

    /// Sends `req`, whose body comes from a source as it is produced, and
    /// waits for the head of the response. The body is sent meanwhile, so
    /// a server may answer before the body is over; what is left of it
    /// then is sent by a task of its own. A body the producer aborts
    /// resets the stream with H3_REQUEST_CANCELLED and fails the request.
    pub(crate) async fn send_streamed(
        &self,
        req: &Request<'_>,
        body: &Rc<BodySource>,
    ) -> Result<Stream, StreamError> {
        let (mut stream, mut cancel) = self.open(req, true).await?;
        write_head(&mut stream, &mut cancel, req).await?;
        let abandon = Abandon::of(&mut stream);
        let mut pump = Box::pin(pump(abandon.clone(), cancel, body.clone()));
        if stream.response_during(|cx| pump.as_mut().poll(cx)).await? {
            drop(self.go_on(abandon, async move {
                let _ = pump.await;
            }));
        }
        Ok(stream)
    }

    /// Goes on with `upload`, what is left of a request's body, in a task of
    /// its own, until it ends or the response is given up: HTTP/3's halves
    /// are independent (unlike with HTTP/2's RST_STREAM), so the rest of the
    /// body would still go out. The connection stays for it, also when the
    /// client is dropped.
    fn go_on(
        &self,
        abandon: Rc<Abandon>,
        upload: impl Future<Output = ()> + 'static,
    ) -> JoinHandle<()> {
        let conn = self.clone();
        giong::spawn(async move {
            let mut upload = pin!(upload);
            poll_fn(|cx| {
                if abandon.response.get() == Fate::GivenUp {
                    // Dropping the upload resets the stream (`Cancel`), and
                    // the producer's next send fails.
                    return Poll::Ready(());
                }
                abandon
                    .waker
                    .set(Some(giong::companion::kept_waker(cx.waker())));
                upload.as_mut().poll(cx)
            })
            .await;
            // Closed now, the connection would drop what is on its way. Who
            // waits for the upload does not wait for that.
            drop(giong::spawn(async move {
                let _ = giong::time::timeout(PATIENCE, conn.shared.quic.flushed()).await;
            }));
        })
    }

    /// Opens a stream for `req`, with nothing written on it yet.
    /// `streamed`: its body comes from a source.
    async fn open(
        &self,
        req: &Request<'_>,
        streamed: bool,
    ) -> Result<(Stream, Cancel), StreamError> {
        let shared = &self.shared;
        let state = &shared.state;
        if let Some(why) = state.closed.borrow().as_ref() {
            return Err(StreamError::Refused(why.clone()));
        }
        // Early data can be replayed (RFC 8470), so only a request that is
        // harmless to repeat goes out in it; others wait for the handshake.
        let bodiless = req.body.is_none() && !streamed;
        let safe = bodiless && matches!(req.method, "GET" | "HEAD" | "OPTIONS");
        if !safe && shared.early.get() {
            // Before the stream is opened, not after: a stream opened now
            // takes a lower number than one a safe request opens next and
            // sends in 0-RTT data, and the server, seeing the higher one
            // in early data, counts every lower stream as opened early too
            // (RFC 9000, section 3.2) and would answer this one 425.
            if let Err(e) = shared.quic.handshake().await {
                state.lost(&e);
                return Err(StreamError::Refused(e.to_string()));
            }
            shared.early.set(false);
        }
        let (send, recv) = match shared.quic.open_bi().await {
            Ok(pair) => pair,
            Err(e) => {
                state.lost(&e);
                return Err(StreamError::Refused(e.to_string()));
            }
        };
        // A request cut short (its future dropped mid-body) is cancelled
        // with H3_REQUEST_CANCELLED, never ended with a FIN inside a frame.
        let mut cancel = Cancel(Some(send));
        let send = cancel.0.as_mut().expect("just put there");
        if state.goaway.get().is_some_and(|first| send.id() >= first) {
            send.reset(Code::RequestCancelled as u32);
            return Err(StreamError::Refused(
                "the server is going away (GOAWAY)".into(),
            ));
        }
        let mut early = send.is_early();
        if early && !safe {
            if let Err(e) = shared.quic.handshake().await {
                state.lost(&e);
                return Err(StreamError::Refused(e.to_string()));
            }
            // Nothing of it goes out in 0-RTT data now: a 425 for it is
            // the server's answer, never a reason to send it again.
            early = false;
        }
        let stream = Stream {
            conn: self.clone(),
            id: send.id(),
            r: Reader::new(recv),
            head: None,
            head_request: req.head_request,
            left: 0,
            received: 0,
            received_any: false,
            trailers: false,
            trailer_fields: None,
            done: false,
            early,
            qpack_waiting: false,
            complete: false,
            abandon: None,
            upload: None,
        };
        Ok((stream, cancel))
    }
}

/// Writes the head of `req` on the stream just opened for it.
async fn write_head(
    stream: &mut Stream,
    cancel: &mut Cancel,
    req: &Request<'_>,
) -> Result<(), StreamError> {
    let send = cancel.0.as_mut().expect("held until the request is out");
    match send.write_all(&head(req, None, 0)).await {
        Ok(()) => Ok(()),
        // A server that has its answer before the request ends (a 413,
        // say) may stop reading: the answer is what matters then.
        Err(e) if giong_quic::reset_code(&e) == Some(Code::NoError as u64) => Ok(()),
        Err(e) => {
            send.reset(Code::RequestCancelled as u32);
            Err(stream.failed(e))
        }
    }
}

/// Writes `piece` of a request whose body is held in memory, and ends the
/// stream after the last one. Gives `cancel` back for the next piece, and
/// `None` once the request is out.
async fn write_piece(
    abandon: Rc<Abandon>,
    mut cancel: Cancel,
    piece: Vec<u8>,
    last: bool,
) -> Result<Option<Cancel>, Unsent> {
    let send = cancel.0.as_mut().expect("held until the body ends");
    let written = taken(&abandon, send.write_chunk(piece.into())).await;
    if written.is_ok() && !last {
        return Ok(Some(cancel));
    }
    let ended = written.and_then(|()| Ok(send.finish()?));
    cancel.over(ended).map(|()| None)
}

/// Waits for `write`, a write of a request's body. A server that has
/// answered whole should still get the rest if it reads it (RFC 9114,
/// section 4.1), but one that never does would take the connection's window
/// from all other requests with it. So the write ends then when it has waited
/// [`PATIENCE`] without the server taking anything (opening its windows,
/// which it does in steps as it reads). On a slow link a step takes longer:
/// while the connection is busy, the write waits [`MAX_WAITS`] times as long.
async fn taken(
    abandon: &Abandon,
    write: impl Future<Output = io::Result<()>>,
) -> Result<(), Unsent> {
    let mut write = pin!(write);
    let mut patience: Option<giong::time::Sleep> = None;
    // How often that ended in a row, and what was sent when it began.
    let (mut waits, mut before) = (0, 0);
    poll_fn(|cx| {
        if let Poll::Ready(written) = write.as_mut().poll(cx) {
            return Poll::Ready(Ok(written?));
        }
        if abandon.response.get() != Fate::Answered {
            return Poll::Pending;
        }
        let sent = abandon.quic.stats().sent_bytes;
        let over = match &mut patience {
            Some(patience) => Pin::new(patience).poll(cx).is_ready(),
            None => false,
        };
        if over {
            waits += 1;
            if waits == MAX_WAITS || sent - before <= BUSY {
                return Poll::Ready(Err(Unsent::NotTaken));
            }
        } else {
            // Not the timer, so the connection woke the write: the server
            // took something.
            waits = 0;
        }
        before = sent;
        let patience = patience.insert(giong::time::sleep(PATIENCE));
        Pin::new(patience).poll(cx).map(|()| Err(Unsent::NotTaken))
    })
    .await
}

/// The source of a streamed request body, shared by [`pump`] and the
/// request: the request takes the source back when the server refused it
/// before anything of the body was taken, so that it can be sent again.
pub(crate) struct BodySource {
    source: RefCell<Option<StreamBody>>,
    pulled: Cell<bool>,
}

impl BodySource {
    pub(crate) fn new(source: StreamBody) -> Self {
        Self {
            source: RefCell::new(Some(source)),
            pulled: Cell::new(false),
        }
    }

    /// The source, if nothing was taken from it.
    pub(crate) fn unused(&self) -> Option<StreamBody> {
        if self.pulled.get() {
            return None;
        }
        self.source.borrow_mut().take()
    }
}

/// Tells the sending of a request's body what became of the response.
struct Abandon {
    quic: Rc<giong_quic::Connection>,
    response: Cell<Fate>,
    /// The task that sends what was left of the body when the head of the
    /// response came.
    waker: Cell<Option<Waker>>,
}

/// What became of a response.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Fate {
    /// It is waited for, read, or kept by the program.
    #[default]
    Held,
    /// It was read to its end, and dropped if the body is streamed: the body
    /// goes on for as long as the server takes it.
    Answered,
    /// It was dropped before its end, timed out or failed: the body ends.
    GivenUp,
}

impl Abandon {
    /// What tells the sending of the body of `stream`'s request.
    fn of(stream: &mut Stream) -> Rc<Self> {
        let abandon = Self {
            quic: stream.conn.shared.quic.clone(),
            response: Cell::default(),
            waker: Cell::default(),
        };
        stream.abandon.insert(Rc::new(abandon)).clone()
    }

    /// Wakes the sending only with news: [`taken`] takes a wake-up for a
    /// sign that the server took something.
    fn tell(&self, fate: Fate) {
        if self.response.replace(fate) != fate {
            if let Some(waker) = self.waker.take() {
                waker.wake();
            }
        }
    }
}

/// Why a request's body did not get out whole.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Unsent {
    /// The producer aborted it.
    Aborted,
    /// The server asked for no more of it (STOP_SENDING), with this code.
    Stopped(u64),
    /// The server, which had answered, took nothing of it for [`PATIENCE`].
    NotTaken,
    /// The connection failed: the response says how.
    Lost,
}

impl Unsent {
    /// What the stream is reset with. A server that has its answer, or is
    /// about to give it, had the request it wanted.
    pub(super) fn code(&self) -> Code {
        match self {
            Unsent::Stopped(code) if *code == Code::NoError as u64 => Code::NoError,
            Unsent::NotTaken => Code::NoError,
            _ => Code::RequestCancelled,
        }
    }
}

impl From<io::Error> for Unsent {
    fn from(e: io::Error) -> Self {
        giong_quic::reset_code(&e).map_or(Unsent::Lost, Unsent::Stopped)
    }
}

/// Sends a streamed request body: each piece as a DATA frame, then the
/// trailer fields in a HEADERS frame if the producer gave any, then the
/// end of the stream.
async fn pump(
    abandon: Rc<Abandon>,
    mut cancel: Cancel,
    body: Rc<BodySource>,
) -> Result<(), Unsent> {
    let mut frame = Vec::with_capacity(16);
    let ended = loop {
        let send = cancel.0.as_mut().expect("held until the body ends");
        // The next piece; or the server, having answered, asks for no more
        // (RFC 9114, section 4.1.2).
        let next = {
            let mut stopped = pin!(send.stopped());
            poll_fn(|cx| {
                if let Poll::Ready(stop) = stopped.as_mut().poll(cx) {
                    return Poll::Ready(Err(stop.map_or_else(Unsent::from, Unsent::Stopped)));
                }
                match &*body.source.borrow() {
                    Some(source) => source.poll_next(cx.waker()).map(Ok),
                    None => Poll::Ready(Ok(Next::Aborted)),
                }
            })
            .await
        };
        let written = match next {
            Ok(Next::Piece(piece)) => {
                body.pulled.set(true);
                if piece.is_empty() {
                    continue;
                }
                frame.clear();
                Header::write(&mut frame, kind::DATA, piece.len() as u64);
                let write = async {
                    send.write_all(&frame).await?;
                    send.write_all(&piece).await
                };
                taken(&abandon, write).await
            }
            Ok(Next::End(trailers)) => {
                body.pulled.set(true);
                let mut written = Ok(());
                if let Some(trailers) = trailers.filter(|t| !t.is_empty()) {
                    frame.clear();
                    write_trailers(&mut frame, &trailers);
                    written = taken(&abandon, send.write_all(&frame)).await;
                }
                break written.and_then(|()| Ok(send.finish()?));
            }
            Ok(Next::Aborted) => Err(Unsent::Aborted),
            Err(unsent) => Err(unsent),
        };
        if written.is_err() {
            break written;
        }
    };
    // Dropped: the producer's next send fails, nothing more is taken. A
    // source nothing was taken from stays, for the request to be sent again
    // (the server rejected it, say), unless the server has its answer.
    let answered = matches!(&ended, Err(unsent) if unsent.code() == Code::NoError);
    if body.pulled.get() || answered {
        drop(body.source.borrow_mut().take());
    }
    cancel.over(ended)
}

/// Appends the HEADERS frame of request trailers. HTTP/3 field names are
/// lowercase (RFC 9114, section 4.2).
fn write_trailers(out: &mut Vec<u8>, trailers: &Trailers) {
    let mut block = Vec::with_capacity(64);
    let mut name = Vec::new();
    Encoder::begin(&mut block);
    for (n, value) in trailers.iter() {
        name.clear();
        name.extend(n.bytes().map(|b| b.to_ascii_lowercase()));
        let index = if value.len() > 256 {
            Index::No
        } else {
            Index::Yes
        };
        Encoder::field(&name, value, index, &mut block);
    }
    Header::write(out, kind::HEADERS, block.len() as u64);
    out.extend_from_slice(&block);
}

/// Holds a request's sending half while it is written: dropped holding
/// it, it resets the stream with H3_REQUEST_CANCELLED.
struct Cancel(Option<SendStream>);

impl Cancel {
    /// The body is out, or stopped before its end: the stream is reset then.
    fn over(mut self, ended: Result<(), Unsent>) -> Result<(), Unsent> {
        if let (Some(mut send), Err(unsent)) = (self.0.take(), &ended) {
            send.reset(unsent.code() as u32);
        }
        ended
    }
}

impl Drop for Cancel {
    fn drop(&mut self) {
        if let Some(mut send) = self.0.take() {
            send.reset(Code::RequestCancelled as u32);
        }
    }
}

/// Opens the client's control stream and sends its settings.
async fn open_control(
    quic: &giong_quic::Connection,
    max_head_size: usize,
    qpack_table_size: u32,
) -> io::Result<SendStream> {
    let mut control = quic.open_uni().await?;
    let mut out = vec![StreamType::CONTROL as u8];
    Settings::write_frame(&mut out, max_head_size as u64, u64::from(qpack_table_size));
    control.write_all(&out).await?;
    Ok(control)
}

/// For a control stream opened in 0-RTT data: once the handshake is over,
/// opens it again if the server refused that data, since it then never
/// saw the client's settings.
async fn settle(
    quic: Rc<giong_quic::Connection>,
    state: Rc<State>,
    max_head_size: usize,
    qpack_table_size: u32,
) {
    let reopened = match quic.handshake().await {
        Ok(true) => return,
        Ok(false) => open_control(&quic, max_head_size, qpack_table_size).await,
        Err(e) => Err(e),
    };
    match reopened {
        Ok(control) => *state.control.borrow_mut() = Some(control),
        Err(e) => state.lost(&e),
    }
}

/// The HEADERS frame of `req`; with `data`, then the header of a DATA frame
/// of that length and room for `room` bytes of it.
fn head(req: &Request<'_>, data: Option<usize>, room: usize) -> Vec<u8> {
    let mut block = Vec::with_capacity(80 + req.path.len());
    Encoder::begin(&mut block);
    Encoder::field(b":method", req.method.as_bytes(), Index::Yes, &mut block);
    Encoder::field(b":scheme", req.scheme.as_bytes(), Index::Yes, &mut block);
    Encoder::field(
        b":authority",
        req.authority.as_bytes(),
        Index::Yes,
        &mut block,
    );
    Encoder::field(b":path", req.path.as_bytes(), Index::Yes, &mut block);
    for (name, value) in req.fields {
        let index = match &**name {
            "authorization" | "cookie" | "proxy-authorization" => Index::Never,
            _ => Index::Yes,
        };
        Encoder::field(name.as_bytes(), value.as_bytes(), index, &mut block);
    }
    // The headers of the frames are written after the block first, for a
    // buffer of just the size: the stream keeps it without another one.
    let fields = block.len();
    Header::write(&mut block, kind::HEADERS, fields as u64);
    let headers = block.len();
    if let Some(len) = data {
        Header::write(&mut block, kind::DATA, len as u64);
    }
    let mut out = Vec::with_capacity(block.len() + room);
    out.extend_from_slice(&block[fields..headers]);
    out.extend_from_slice(&block[..fields]);
    out.extend_from_slice(&block[headers..]);
    out
}

/// What stops the reading of a stream.
enum Fail {
    /// The stream or the connection failed under it.
    Io(io::Error),
    /// The server broke the protocol: a connection error.
    Conn(frame::Error),
}

impl From<frame::Error> for Fail {
    fn from(e: frame::Error) -> Self {
        Fail::Conn(e)
    }
}

/// A stream ends inside a frame (RFC 9114, section 7.1).
const CUT: frame::Error = frame::Error::new(Code::FrameError, "a stream ends inside a frame");

/// A stream being read: frames are cut out of what has arrived.
struct Reader {
    recv: RecvStream,
    /// What was read and not used yet starts at `at`.
    buf: Vec<u8>,
    at: usize,
    ended: bool,
}

impl Reader {
    fn new(recv: RecvStream) -> Self {
        Self {
            recv,
            buf: Vec::new(),
            at: 0,
            ended: false,
        }
    }

    fn rest(&self) -> &[u8] {
        &self.buf[self.at..]
    }

    fn consume(&mut self, n: usize) {
        self.at += n;
        if self.at == self.buf.len() {
            self.buf.clear();
            self.at = 0;
        }
    }

    /// Reads more of the stream; `false` at its end.
    async fn fill(&mut self) -> Result<bool, Fail> {
        if self.ended {
            return Ok(false);
        }
        match self.recv.read().await {
            Ok(Some(bytes)) => {
                if self.at > 0 {
                    self.buf.drain(..self.at);
                    self.at = 0;
                }
                self.buf.extend_from_slice(&bytes);
                Ok(true)
            }
            Ok(None) => {
                self.ended = true;
                Ok(false)
            }
            Err(e) => Err(Fail::Io(e)),
        }
    }

    /// The next frame header; `None` if the stream ends where a frame
    /// would start.
    async fn header(&mut self, on: On) -> Result<Option<Header>, Fail> {
        loop {
            if let Need::Got(header) = Header::read(self.rest(), on)? {
                self.consume(header.size);
                return Ok(Some(header));
            }
            if !self.fill().await? {
                if self.rest().is_empty() {
                    return Ok(None);
                }
                return Err(CUT.into());
            }
        }
    }

    /// The whole payload of a frame, `len` bytes.
    async fn exact(&mut self, len: usize) -> Result<Vec<u8>, Fail> {
        while self.rest().len() < len {
            if !self.fill().await? {
                return Err(CUT.into());
            }
        }
        let payload = self.rest()[..len].to_vec();
        self.consume(len);
        Ok(payload)
    }

    /// Reads past `len` bytes of payload without keeping them.
    async fn skip(&mut self, mut len: u64) -> Result<(), Fail> {
        loop {
            let n = (self.rest().len() as u64).min(len) as usize;
            self.consume(n);
            len -= n as u64;
            if len == 0 {
                return Ok(());
            }
            if !self.fill().await? {
                return Err(CUT.into());
            }
        }
    }
}

/// A request sent, and its response as it arrives.
pub(crate) struct Stream {
    conn: Connection,
    id: u64,
    r: Reader,
    head: Option<ResponseHead>,
    head_request: bool,
    /// Bytes that remain of the DATA frame being read.
    left: u64,
    /// Bytes of body read so far.
    received: u64,
    /// Something of the response has arrived.
    received_any: bool,
    /// The trailers were read: only the end of the stream may follow.
    trailers: bool,
    /// The trailer fields the response ended with, if any.
    trailer_fields: Option<Box<Trailers>>,
    /// The response ended and was read, or failed.
    done: bool,
    /// The stream was opened before the handshake ended, so the request
    /// may have gone out in 0-RTT data.
    early: bool,
    /// A field section waits for insertions on the server's encoder
    /// stream. Given up then, the decoder has told the encoder already.
    qpack_waiting: bool,
    /// The whole response was read.
    complete: bool,
    /// Tells the sending of the request's body what became of the response.
    abandon: Option<Rc<Abandon>>,
    /// The task that sends what was left of a body held in memory when the
    /// head of the response came.
    upload: Option<JoinHandle<()>>,
}

impl Stream {
    /// What a failure under the stream means for the request.
    fn failed(&mut self, e: io::Error) -> StreamError {
        self.give_up();
        let state = &self.conn.shared.state;
        if giong::error::code(&e) == Some(giong::error::Code::QuicEarlyDataRejected) {
            return StreamError::Refused(
                "the server refused the 0-RTT data the request went out in".into(),
            );
        }
        match giong_quic::reset_code(&e) {
            Some(code) if code == Code::RequestRejected as u64 => rejected(),
            Some(code) => StreamError::Reset(format!(
                "the server reset the stream with error code {code:#x}"
            )),
            None => {
                state.lost(&e);
                let message = state
                    .closed
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| e.to_string());
                // The server names the streams it did not handle before
                // it goes (section 5.2).
                if state.goaway.get().is_some_and(|first| self.id >= first) {
                    StreamError::Refused(message)
                } else {
                    StreamError::Closed {
                        message,
                        received: self.received_any,
                    }
                }
            }
        }
    }

    /// The server broke the protocol on this stream in a way that ends
    /// the connection.
    fn broke(&mut self, error: frame::Error) -> StreamError {
        self.give_up();
        let shared = &self.conn.shared;
        shared.state.fail(&shared.quic, error);
        StreamError::Protocol(error.what.to_owned())
    }

    fn stop(&mut self, fail: Fail) -> StreamError {
        match fail {
            Fail::Io(e) => self.failed(e),
            Fail::Conn(error) => self.broke(error),
        }
    }

    /// A malformed response (section 4.1.2): the stream alone is given up.
    fn malformed(&mut self, what: &str) -> StreamError {
        self.cancel_as(Code::MessageError);
        StreamError::Protocol(what.to_owned())
    }

    /// Reads and decodes the field section of a HEADERS frame.
    async fn fields(&mut self, len: u64) -> Result<Decoded, StreamError> {
        let max = self.conn.shared.max_head_size;
        // What the client said it accepts counts decoded sizes; an encoded
        // section is never larger than that by more than a little.
        if len > (max as u64).saturating_mul(2).saturating_add(1024) {
            // Given up undecoded: `cancel` tells the server's encoder.
            self.cancel_as(Code::ExcessiveLoad);
            return Err(too_large(max));
        }
        let block = match self.r.exact(len as usize).await {
            Ok(block) => block,
            Err(fail) => return Err(self.stop(fail)),
        };
        let mut d = Decoded::default();
        let field = |name: &[u8], value: &[u8]| check_field(&mut d, max, name, value);
        let state = self.conn.shared.state.clone();
        let decoded = match &state.qpack {
            Some(decoder) => {
                // Dropped while it waits, the decode cancels the stream
                // for the encoder itself.
                self.qpack_waiting = true;
                let decoded = decoder.decode(self.id, &block, field).await;
                self.qpack_waiting = false;
                decoded
            }
            None => qpack::decode(&block, field),
        };
        if let Err(error) = decoded {
            return Err(self.broke(error));
        }
        if d.size > max {
            self.cancel_as(Code::ExcessiveLoad);
            return Err(too_large(max));
        }
        if let Some(what) = d.malformed {
            return Err(self.malformed(what));
        }
        Ok(d)
    }

    /// Waits for the head of the final response (1xx responses are
    /// skipped).
    pub(crate) async fn response(&mut self) -> Result<(), StreamError> {
        let mut informational = 0;
        loop {
            let header = match self.r.header(On::Response).await {
                Ok(Some(header)) => header,
                Ok(None) => {
                    self.give_up();
                    return Err(StreamError::Closed {
                        message: "the server ended the stream without a response".into(),
                        received: self.received_any,
                    });
                }
                Err(fail) => return Err(self.stop(fail)),
            };
            self.received_any = true;
            match header.kind {
                kind::HEADERS => {
                    let d = self.fields(header.len).await?;
                    let Some(status) = d.status else {
                        return Err(self.malformed("a response without :status"));
                    };
                    if status == 101 {
                        return Err(
                            self.malformed("101 (Switching Protocols), which HTTP/3 forbids")
                        );
                    }
                    if status < 200 {
                        // As over HTTP/1.1 and HTTP/2: a server that only
                        // ever sends 1xx answers is told apart from a slow
                        // one, instead of holding the request to its timeout.
                        informational += 1;
                        if informational > MAX_INFORMATIONAL {
                            return Err(self.malformed("more than 32 1xx responses"));
                        }
                        continue;
                    }
                    self.head = Some(ResponseHead {
                        status,
                        bytes: d.bytes,
                        fields: d.fields,
                        content_length: d.content_length,
                    });
                    return Ok(());
                }
                kind::DATA => {
                    return Err(self.broke(frame::Error::new(
                        Code::FrameUnexpected,
                        "DATA before the response head",
                    )));
                }
                _ => {
                    if let Err(fail) = self.r.skip(header.len).await {
                        return Err(self.stop(fail));
                    }
                }
            }
        }
    }

    /// Waits for the head of the response while the request's body goes out,
    /// which `upload` does when it is polled. Returns whether some of the
    /// body is left.
    async fn response_during(
        &mut self,
        mut upload: impl FnMut(&mut Context<'_>) -> Poll<Result<(), Unsent>>,
    ) -> Result<bool, StreamError> {
        let mut uploading = true;
        // The code the server stopped the body with, and how long its answer
        // is waited for.
        let mut stopped = None;
        let unanswered = {
            let mut response = pin!(self.response());
            poll_fn(|cx| {
                let ended = if uploading { upload(cx) } else { Poll::Pending };
                if let Poll::Ready(ended) = ended {
                    uploading = false;
                    match ended {
                        Err(Unsent::Aborted) => {
                            return Poll::Ready(Err(StreamError::Reset(
                                "the request body was aborted (RequestBody::abort), so the \
                                 request was cancelled"
                                    .into(),
                            )));
                        }
                        // With H3_NO_ERROR the answer is there or comes: it
                        // is what matters then (a 413, say).
                        Err(Unsent::Stopped(code)) if code != Code::NoError as u64 => {
                            // A server that rejects or cancels a request
                            // resets its own side too (RFC 9114, section
                            // 4.1.1). One that does not may have dropped the
                            // body on its way to an answer, which is worth a
                            // short wait; to a rejected one none comes.
                            let rejected = code == Code::RequestRejected as u64;
                            let wait = if rejected { Duration::ZERO } else { PATIENCE };
                            stopped = Some((code, giong::time::sleep(wait)));
                        }
                        _ => {}
                    }
                }
                if let Poll::Ready(answered) = response.as_mut().poll(cx) {
                    return Poll::Ready(answered.map(|()| None));
                }
                match &mut stopped {
                    Some((code, wait)) => Pin::new(wait).poll(cx).map(|()| Ok(Some(*code))),
                    None => Poll::Pending,
                }
            })
            .await?
        };
        match unanswered {
            None => Ok(uploading),
            Some(code) => {
                self.cancel();
                if code == Code::RequestRejected as u64 {
                    return Err(rejected());
                }
                Err(StreamError::Reset(format!(
                    "the server stopped the request's body with error code {code:#x} and did \
                     not answer"
                )))
            }
        }
    }

    /// The head of the response, once [`response`](Self::response) has
    /// returned it.
    pub(crate) fn head(&self) -> &ResponseHead {
        self.head
            .as_ref()
            .expect("the head is read before anything asks for it")
    }

    /// The head's field positions, taken once for the response the caller
    /// builds: nothing here reads them after.
    pub(crate) fn take_fields(&mut self) -> Vec<(std::ops::Range<usize>, std::ops::Range<usize>)> {
        self.head
            .as_mut()
            .map(|head| std::mem::take(&mut head.fields))
            .unwrap_or_default()
    }

    /// The response has no body whatever its fields say.
    fn bodiless(&self) -> bool {
        self.head_request || matches!(self.head().status, 204 | 304)
    }

    /// The length of the body, when known: none for a `HEAD` request or
    /// a `204` or `304` answer, otherwise what `content-length` says.
    /// The trailer fields the response ended with: there once the body
    /// has been read to its end, if the server sent any.
    pub(crate) fn trailers(&self) -> Option<&Trailers> {
        self.trailer_fields.as_deref()
    }

    pub(crate) fn body_length(&self) -> Option<u64> {
        if self.bodiless() {
            Some(0)
        } else {
            self.head().content_length
        }
    }

    /// Appends what has arrived of the body to `out`, waiting for some if
    /// nothing has, about `limit` bytes at most. Returns `false`, with
    /// nothing appended, at the end, once a request's body held in memory is
    /// out too, or not taken any more: who sends one after the other to a
    /// slow server is held back by it, and holds one body at a time.
    ///
    /// Cancel safe at the end: called again, it goes on waiting.
    pub(crate) async fn read(
        &mut self,
        out: &mut Vec<u8>,
        limit: usize,
    ) -> Result<bool, StreamError> {
        loop {
            if self.done {
                return Ok(false);
            }
            if self.left > 0 {
                if self.r.rest().is_empty() {
                    match self.r.fill().await {
                        Ok(true) => {}
                        Ok(false) => return Err(self.broke(CUT)),
                        Err(fail) => return Err(self.stop(fail)),
                    }
                    continue;
                }
                let n = (self.r.rest().len() as u64)
                    .min(self.left)
                    .min(limit.max(1) as u64) as usize;
                out.extend_from_slice(&self.r.rest()[..n]);
                self.r.consume(n);
                self.left -= n as u64;
                self.received += n as u64;
                let length = self.head().content_length;
                if self.bodiless() {
                    return Err(self.malformed("a body in a response that cannot have one"));
                }
                if length.is_some_and(|cl| self.received > cl) {
                    return Err(self.malformed("a body longer than its content-length"));
                }
                return Ok(true);
            }
            let header = match self.r.header(On::Response).await {
                Ok(Some(header)) => header,
                Ok(None) => {
                    let length = self.head().content_length;
                    if !self.bodiless() && length.is_some_and(|cl| cl != self.received) {
                        return Err(self.malformed("a body shorter than its content-length"));
                    }
                    if let (Some(abandon), Some(upload)) = (&self.abandon, &mut self.upload) {
                        abandon.tell(Fate::Answered);
                        let _ = upload.await;
                        self.upload = None;
                    }
                    self.done = true;
                    self.complete = true;
                    return Ok(false);
                }
                Err(fail) => return Err(self.stop(fail)),
            };
            match header.kind {
                kind::DATA | kind::HEADERS if self.trailers => {
                    return Err(self.broke(frame::Error::new(
                        Code::FrameUnexpected,
                        "a frame after the trailers",
                    )));
                }
                kind::DATA => self.left = header.len,
                kind::HEADERS => {
                    let d = self.fields(header.len).await?;
                    if d.status.is_some() {
                        return Err(self.malformed("trailers with a :status"));
                    }
                    self.trailers = true;
                    let mut trailers = Trailers::new();
                    for (name, value) in &d.fields {
                        // Checked when the block was decoded.
                        trailers.received(&d.bytes[name.clone()], &d.bytes[value.clone()]);
                    }
                    if !trailers.is_empty() {
                        self.trailer_fields = Some(Box::new(trailers));
                    }
                }
                _ => {
                    if let Err(fail) = self.r.skip(header.len).await {
                        return Err(self.stop(fail));
                    }
                }
            }
        }
    }

    /// Whether the body has been read to its end (or failed).
    /// Whether the request may have gone out in 0-RTT data.
    pub(crate) fn was_early(&self) -> bool {
        self.early
    }

    pub(crate) fn is_done(&self) -> bool {
        self.done
    }

    /// Stops reading: the server is told the response is not wanted.
    pub(crate) fn cancel(&mut self) {
        self.cancel_as(Code::RequestCancelled);
    }

    /// The response ends before its end was read, and what is left of the
    /// request's body goes with it, even while the program keeps it.
    fn give_up(&mut self) {
        self.done = true;
        if let Some(abandon) = &self.abandon {
            abandon.tell(Fate::GivenUp);
        }
    }

    /// Stops reading with `code`, unless the stream is over.
    fn cancel_as(&mut self, code: Code) {
        if !self.done {
            self.give_up();
            self.r.recv.stop(code as u32);
            if !self.qpack_waiting {
                self.conn.shared.state.unread(self.id, self.early);
            }
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.cancel();
        if let (Some(abandon), true) = (&self.abandon, self.complete) {
            abandon.tell(Fate::Answered);
        }
    }
}

fn rejected() -> StreamError {
    StreamError::Refused("the server rejected the request unprocessed (H3_REQUEST_REJECTED)".into())
}

fn too_large(max: usize) -> StreamError {
    StreamError::TooLarge(format!(
        "the response head is larger than {max} bytes (ClientBuilder::max_head_size)"
    ))
}

/// Takes the streams the server opens, for as long as the connection
/// lives.
async fn server_streams(quic: Rc<giong_quic::Connection>, state: Rc<State>) {
    loop {
        let recv = match quic.accept_uni().await {
            Ok(recv) => recv,
            Err(e) => {
                state.lost(&e);
                return;
            }
        };
        let (quic, state) = (quic.clone(), state.clone());
        drop(giong::spawn(async move {
            let mut r = Reader::new(recv);
            match server_stream(&state, &mut r).await {
                Ok(()) => {}
                Err(Fail::Conn(error)) => state.fail(&quic, error),
                // A stream that is not critical may be reset.
                Err(Fail::Io(e)) if giong_quic::reset_code(&e).is_some() => {}
                Err(Fail::Io(e)) => state.lost(&e),
            }
        }));
    }
}

/// The server's critical stream `bit` exists once.
fn critical(state: &State, bit: u8) -> Result<(), Fail> {
    if state.critical.get() & bit != 0 {
        return Err(frame::Error::new(
            Code::StreamCreationError,
            "a second control or QPACK stream",
        )
        .into());
    }
    state.critical.set(state.critical.get() | bit);
    Ok(())
}

const CLOSED_CRITICAL: frame::Error =
    frame::Error::new(Code::ClosedCriticalStream, "a critical stream was closed");

/// Reads one unidirectional stream of the server's to its end.
async fn server_stream(state: &State, r: &mut Reader) -> Result<(), Fail> {
    let kind = loop {
        if let Some((kind, used)) = frame::read_varint(r.rest()) {
            r.consume(used);
            break kind;
        }
        if !r.fill().await? {
            // Ended before it said what it was: nothing to hold against it.
            return Ok(());
        }
    };
    match StreamType::from_id(kind) {
        StreamType::Control => {
            critical(state, 1)?;
            kept_open(control_stream(state, r).await)
        }
        StreamType::QpackEncoder => {
            critical(state, 2)?;
            kept_open(match &state.qpack {
                Some(decoder) => qpack_stream(r, |buf| decoder.encoder_stream(buf)).await,
                None => qpack_stream(r, qpack::encoder_stream).await,
            })
        }
        StreamType::QpackDecoder => {
            critical(state, 4)?;
            kept_open(qpack_stream(r, qpack::decoder_stream).await)
        }
        // The client allows no push (section 4.6).
        StreamType::Push => Err(frame::Error::new(
            Code::IdError,
            "a push stream although no push was allowed",
        )
        .into()),
        StreamType::Unknown(_) => {
            r.recv.stop(Code::StreamCreationError as u32);
            Ok(())
        }
    }
}

/// A critical stream the server reset is one it closed (section 6.2.1).
fn kept_open(read: Result<(), Fail>) -> Result<(), Fail> {
    match read {
        Err(Fail::Io(e)) if giong_quic::reset_code(&e).is_some() => Err(CLOSED_CRITICAL.into()),
        other => other,
    }
}

/// A QPACK stream of the server's: checked to carry nothing the client did
/// not allow, for as long as the connection lives.
async fn qpack_stream(
    r: &mut Reader,
    mut check: impl FnMut(&[u8]) -> Result<usize, frame::Error>,
) -> Result<(), Fail> {
    loop {
        let used = check(r.rest())?;
        r.consume(used);
        if !r.fill().await? {
            return Err(CLOSED_CRITICAL.into());
        }
    }
}

/// The server's control stream: SETTINGS first, then GOAWAY when it wants
/// no more requests.
async fn control_stream(state: &State, r: &mut Reader) -> Result<(), Fail> {
    let mut first = true;
    let mut unknown = frame::Budget::new(MAX_UNKNOWN_FRAMES);
    loop {
        let Some(header) = r.header(On::Control).await? else {
            return Err(CLOSED_CRITICAL.into());
        };
        if first && header.kind != kind::SETTINGS {
            return Err(frame::Error::new(
                Code::MissingSettings,
                "the control stream does not start with SETTINGS",
            )
            .into());
        }
        match header.kind {
            kind::SETTINGS if !first => {
                return Err(
                    frame::Error::new(Code::FrameUnexpected, "a second SETTINGS frame").into(),
                );
            }
            kind::SETTINGS => {
                if header.len > MAX_SETTINGS_FRAME {
                    return Err(frame::Error::new(
                        Code::ExcessiveLoad,
                        "a SETTINGS frame too large",
                    )
                    .into());
                }
                // Nothing in them changes what this client sends: its
                // encoder uses no dynamic table, and its field sections
                // are what the program gave it. They are checked all the
                // same.
                let payload = r.exact(header.len as usize).await?;
                Settings::parse(&payload)?;
            }
            kind::GOAWAY => {
                let id = single_id(r, header.len).await?;
                // A client-initiated bidirectional stream (section 5.2).
                if id % 4 != 0 {
                    return Err(frame::Error::new(
                        Code::IdError,
                        "GOAWAY names what is not a request stream",
                    )
                    .into());
                }
                if state.goaway.get().is_some_and(|last| id > last) {
                    return Err(frame::Error::new(
                        Code::IdError,
                        "the identifier in GOAWAY went up",
                    )
                    .into());
                }
                state.goaway.set(Some(id));
            }
            // Only a client sends MAX_PUSH_ID (section 7.2.7).
            kind::MAX_PUSH_ID => {
                return Err(
                    frame::Error::new(Code::FrameUnexpected, "MAX_PUSH_ID from a server").into(),
                );
            }
            // No push was allowed, so there is none to cancel.
            kind::CANCEL_PUSH => {
                single_id(r, header.len).await?;
                return Err(frame::Error::new(
                    Code::IdError,
                    "CANCEL_PUSH for a push that was not allowed",
                )
                .into());
            }
            _ => {
                if !unknown.take() {
                    return Err(frame::Error::new(
                        Code::ExcessiveLoad,
                        "too many unknown frames in a second",
                    )
                    .into());
                }
                r.skip(header.len).await?;
            }
        }
        first = false;
    }
}

/// The integer that GOAWAY and CANCEL_PUSH hold.
async fn single_id(r: &mut Reader, len: u64) -> Result<u64, Fail> {
    if len > MAX_SETTINGS_FRAME {
        return Err(frame::Error::new(Code::ExcessiveLoad, "a control frame too large").into());
    }
    if len > 8 {
        return Err(frame::Error::new(
            Code::FrameError,
            "a frame that holds one integer has another length",
        )
        .into());
    }
    let payload = r.exact(len as usize).await?;
    Ok(frame::parse_single_id(&payload)?)
}
