//! WebSocket (RFC 6455) for giong-http servers, with permessage-deflate
//! (RFC 7692) on giong-flate. Behind the `websocket` feature.
//!
//! A handler answers an upgrade request with [`upgrade`]; once the `101`
//! is sent, the connection runs `on_open` in a task of its own, and lives
//! as long as that future does.
//!
//! ```no_run
//! use giong_http::websocket::{self, Config};
//! use giong_http::{Request, Response};
//!
//! async fn handler(req: Request) -> Response {
//!     match req.path() {
//!         "/echo" => websocket::upgrade(&req, &Config::new(), |ws| async move {
//!             // `Ok(None)`: the peer closed; an error: the connection failed.
//!             while let Ok(Some(msg)) = ws.recv().await {
//!                 if ws.send(msg).await.is_err() {
//!                     break;
//!                 }
//!             }
//!         }),
//!         _ => Response::new(404),
//!     }
//! }
//! ```
//!
//! What giong does without being asked: it answers pings, sends a ping to a
//! peer that has been quiet for half the idle timeout and closes the
//! connection when the peer stays quiet for all of it, answers the peer's
//! close frame and closes the connection after it, fails the connection
//! with the right close code (and a `GIONG-E` code) when the peer breaks
//! the protocol, sends a non-UTF-8 text message or a message larger than
//! the limit, and sends `1001 Going Away` when the runtime shuts down.
//!
//! To send one message to many connections, encode it once as a
//! [`Frame`] and [`queue`](WebSocket::queue) it on each: every connection
//! sends the same bytes, and large frames go out from the one buffer
//! without a copy (zero-copy sends where the kernel allows them).

mod deflate;
pub(crate) mod frame;
#[cfg(any(test, fuzzing))]
pub(crate) mod fuzzing;
mod handshake;
mod sha1;
mod socket;

use std::cell::Cell;
use std::fmt;
use std::future::Future;
use std::hash::BuildHasher;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use crate::{Request, Response, Transport};

pub(crate) use socket::{Inner, Io, Settings};

/// How a server negotiates permessage-deflate (RFC 7692) with clients
/// that offer it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Compression {
    /// No compression (the default).
    #[default]
    Off,
    /// Each message is compressed on its own, with no window kept from one
    /// message to the next on either side, so one compressor and one
    /// decoder per worker serve every connection: no memory per
    /// connection. Compresses repetitive messages (JSON with the same
    /// keys) less than [`Dedicated`](Self::Dedicated).
    Shared,
    /// Each side keeps its window across messages (32 KiB, or the smaller
    /// one a client asks the server for), as the client asks, for the best
    /// ratio on small repetitive messages. Costs a
    /// compressor (about 300 KiB) and a decoder (about 33 KiB) per
    /// connection: for a few connections, not for many.
    Dedicated,
}

/// Which browser origins may open a WebSocket.
#[derive(Clone, Debug)]
enum Origins {
    /// An `Origin` whose host and port are the request's `Host`.
    SameHost,
    Any,
    List(Vec<String>),
}

/// The settings of the WebSockets [`upgrade`] opens. Built once, shared by
/// every upgrade of an endpoint.
///
/// ```
/// use giong_http::websocket::{Compression, Config};
/// use std::time::Duration;
///
/// let config = Config::new()
///     .max_message_size(64 * 1024)
///     .idle_timeout(Duration::from_secs(60))
///     .compression(Compression::Shared)
///     .protocols(["graphql-transport-ws"]);
/// ```
#[derive(Clone, Debug)]
pub struct Config {
    max_message_size: usize,
    idle_timeout: Duration,
    max_queued_bytes: usize,
    compression: Compression,
    protocols: Vec<String>,
    origins: Origins,
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

impl Config {
    /// The defaults: messages up to 1 MiB, a 120-second idle timeout (a
    /// ping after 60 quiet seconds), 1 MiB of queued frames per
    /// connection, no compression, no subprotocol, and only browser pages
    /// from the same host (see [`allow_origin`](Self::allow_origin)).
    pub fn new() -> Self {
        Self {
            max_message_size: 1024 * 1024,
            idle_timeout: Duration::from_secs(120),
            max_queued_bytes: 1024 * 1024,
            compression: Compression::Off,
            protocols: Vec::new(),
            origins: Origins::SameHost,
        }
    }

    /// The largest message received, in bytes, after decompression; a
    /// larger one fails the connection with close code 1009 and
    /// `GIONG-E1128`. 1 MiB by default.
    pub fn max_message_size(mut self, bytes: usize) -> Self {
        self.max_message_size = bytes;
        self
    }

    /// How long the peer may send nothing. After half of it giong sends a
    /// ping, which any live peer answers; after all of it the connection
    /// fails with `GIONG-E1131`. 120 seconds by default; `Duration::MAX`
    /// for none (no pings either).
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// How many bytes [`WebSocket::queue`] lets wait for a slow peer before
    /// it refuses more (`GIONG-E1133`). 1 MiB by default. `send` is not
    /// limited: it waits for its own message to be written.
    pub fn max_queued_bytes(mut self, bytes: usize) -> Self {
        self.max_queued_bytes = bytes;
        self
    }

    /// Whether to agree to permessage-deflate when a client offers it;
    /// [`Compression::Off`] by default.
    pub fn compression(mut self, compression: Compression) -> Self {
        self.compression = compression;
        self
    }

    /// The subprotocols this endpoint speaks, best first. The first one the
    /// client also offers (`Sec-WebSocket-Protocol`) is chosen, and
    /// [`WebSocket::protocol`] returns it; none if the client offers none
    /// of them.
    pub fn protocols<I, S>(mut self, protocols: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.protocols = protocols.into_iter().map(Into::into).collect();
        self
    }

    /// Lets browser pages from `origin` (`"https://app.example.com"`, as
    /// browsers send it in `Origin`) open WebSockets here. Once any origin
    /// is listed, only the listed ones may.
    ///
    /// By default only pages from the same host may: an `Origin` whose
    /// host and port are not the request's `Host` gets `403` (cross-site
    /// WebSocket hijacking: a browser sends the user's cookies with a
    /// WebSocket opened by any site). Requests without `Origin` (clients
    /// that are not browsers) are not checked.
    pub fn allow_origin(mut self, origin: impl Into<String>) -> Self {
        match &mut self.origins {
            Origins::List(list) => list.push(origin.into()),
            other => *other = Origins::List(vec![origin.into()]),
        }
        self
    }

    /// Lets pages from every origin open WebSockets here: for public
    /// endpoints, or ones that check a token of their own rather than
    /// cookies.
    pub fn any_origin(mut self) -> Self {
        self.origins = Origins::Any;
        self
    }

    #[cfg(feature = "client")]
    pub(crate) fn offered_protocols(&self) -> &[String] {
        &self.protocols
    }

    #[cfg(feature = "client")]
    pub(crate) fn compression_mode(&self) -> Compression {
        self.compression
    }

    fn settings(&self) -> Settings {
        Settings {
            max_message: self.max_message_size,
            idle: self.idle_timeout,
            max_queued: self.max_queued_bytes,
        }
    }
}

/// A message: text (valid UTF-8, checked) or binary.
#[derive(Clone, PartialEq, Eq)]
pub enum Message {
    /// A text message.
    Text(String),
    /// A binary message.
    Binary(Vec<u8>),
}

impl Message {
    /// The payload's bytes.
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Message::Text(s) => s.as_bytes(),
            Message::Binary(b) => b,
        }
    }

    /// The text, if it is a text message.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Message::Text(s) => Some(s),
            Message::Binary(_) => None,
        }
    }

    /// The payload, as bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Message::Text(s) => s.into_bytes(),
            Message::Binary(b) => b,
        }
    }
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Message::Text(s) if s.len() <= 64 => write!(f, "Text({s:?})"),
            Message::Text(s) => write!(f, "Text({} bytes)", s.len()),
            Message::Binary(b) => write!(f, "Binary({} bytes)", b.len()),
        }
    }
}

impl From<String> for Message {
    fn from(s: String) -> Self {
        Message::Text(s)
    }
}

impl From<&str> for Message {
    fn from(s: &str) -> Self {
        Message::Text(s.to_owned())
    }
}

impl From<Vec<u8>> for Message {
    fn from(b: Vec<u8>) -> Self {
        Message::Binary(b)
    }
}

impl From<&[u8]> for Message {
    fn from(b: &[u8]) -> Self {
        Message::Binary(b.to_vec())
    }
}

/// A close code (RFC 6455, section 7.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CloseCode(pub u16);

impl CloseCode {
    /// 1000: done.
    pub const NORMAL: CloseCode = CloseCode(1000);
    /// 1001: the endpoint goes away (a server shutting down, a page left).
    pub const GOING_AWAY: CloseCode = CloseCode(1001);
    /// 1002: the peer broke the protocol.
    pub const PROTOCOL_ERROR: CloseCode = CloseCode(1002);
    /// 1003: a kind of message the endpoint does not take.
    pub const UNSUPPORTED: CloseCode = CloseCode(1003);
    /// 1005: the close frame had no code. Reported, never sent.
    pub const NO_STATUS: CloseCode = CloseCode(1005);
    /// 1007: a message's data does not fit its type (text not UTF-8).
    pub const INVALID_DATA: CloseCode = CloseCode(1007);
    /// 1008: a message breaks the endpoint's policy.
    pub const POLICY: CloseCode = CloseCode(1008);
    /// 1009: a message too large to take.
    pub const TOO_LARGE: CloseCode = CloseCode(1009);
    /// 1011: the server failed (a handler that panicked).
    pub const INTERNAL_ERROR: CloseCode = CloseCode(1011);
    /// 1012: the service restarts.
    pub const RESTART: CloseCode = CloseCode(1012);
    /// 1013: try again later.
    pub const TRY_AGAIN_LATER: CloseCode = CloseCode(1013);
}

/// The close frame the peer sent: its code and reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseFrame {
    /// The code; [`CloseCode::NO_STATUS`] if the frame had none.
    pub code: CloseCode,
    /// The reason, possibly empty.
    pub reason: String,
}

/// A message encoded once, to be sent to many connections
/// ([`WebSocket::queue`], [`WebSocket::send_frame`]): a broadcast costs one
/// encoding and one buffer, whatever the number of connections. Cloning
/// is cheap (a reference count).
///
/// Frames are not compressed. A client connection masks each frame it
/// sends, so on a client the bytes are copied and masked per send.
#[derive(Clone)]
pub struct Frame {
    bytes: Rc<[u8]>,
}

impl Frame {
    /// A text message.
    pub fn text(text: &str) -> Self {
        Self::encode(frame::TEXT, text.as_bytes())
    }

    /// A binary message.
    pub fn binary(data: &[u8]) -> Self {
        Self::encode(frame::BINARY, data)
    }

    fn encode(opcode: u8, payload: &[u8]) -> Self {
        let mut buf = Vec::with_capacity(frame::head_size(payload.len(), false) + payload.len());
        frame::write_head(&mut buf, true, false, opcode, payload.len(), None);
        buf.extend_from_slice(payload);
        Self { bytes: buf.into() }
    }

    /// The frame's size on the wire, head included.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Never: a frame has at least its head.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Frame({} bytes)", self.bytes.len())
    }
}

/// An open WebSocket. Clones are handles to the same connection, for a
/// task that sends while another receives, or for a list of subscribers.
///
/// Only one task may [`recv`](Self::recv) at a time; any number may send.
/// Their frames go out in one queue, so writing them is charged to none of the
/// tasks' budgets ([`giong::budget`]): a tenant that has used up its own holds
/// up nobody else's messages.
///
/// The connection lives as long as the `on_open` future given to
/// [`upgrade`]: when it returns, giong closes the connection (with `1000`
/// if it was not closed), and the clones left can only fail.
#[derive(Clone)]
pub struct WebSocket {
    inner: Rc<Inner>,
}

impl fmt::Debug for WebSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSocket")
            .field("peer", &self.inner.peer_addr())
            .field("protocol", &self.inner.protocol())
            .field("closed", &self.inner.is_closed())
            .finish()
    }
}

impl WebSocket {
    /// The next message. `Ok(None)` once the connection has closed cleanly
    /// (the peer's close frame, answered; or ours, answered or timed out),
    /// and from then on.
    ///
    /// Pings are answered and pongs taken here, so keep a task receiving
    /// for as long as the connection is open.
    ///
    /// Cancel safe: dropping the future loses nothing; a message that has
    /// partly arrived stays with the connection for the next call (use it
    /// in a `select` with a channel).
    ///
    /// # Errors
    ///
    /// The connection failed; nothing more can be received. Codes:
    /// `GIONG-E1126` (the peer broke the protocol: close code 1002 was
    /// sent), `E1127` (text not UTF-8: 1007), `E1128` (a message over
    /// `max_message_size`: 1009), `E1130` (the peer closed the connection
    /// without a close frame), `E1131` (the peer stayed quiet past the idle
    /// timeout), `E1132` (a compressed message could not be decoded:
    /// 1007), or the transport's error.
    ///
    /// # Panics
    ///
    /// If another task is receiving on this connection.
    pub async fn recv(&self) -> io::Result<Option<Message>> {
        self.inner.recv().await
    }

    /// Sends a message ([`Message`], `&str`, `String`, `Vec<u8>` or
    /// `&[u8]`), and returns once it is written. With permessage-deflate
    /// agreed, messages from 64 bytes are compressed.
    ///
    /// While received messages wait to be read (a client sent several at
    /// once), it returns once the message is queued instead: the answers
    /// to all of them leave in one write, made as soon as this task waits
    /// for something, and a failure shows on the next call. A queue over
    /// [`Config::max_queued_bytes`] still waits.
    ///
    /// Not cancel safe for the task that happens to write: if its future
    /// is dropped part-way, the connection cannot send anything more
    /// (`GIONG-E1129` from then on), as a frame may have been cut.
    ///
    /// # Errors
    ///
    /// `GIONG-E1129` once the connection is closing or closed, or the
    /// transport's error.
    pub async fn send(&self, msg: impl Into<Message>) -> io::Result<()> {
        self.inner.send(msg.into()).await
    }

    /// Sends a frame encoded once for many connections, and returns once it
    /// is written. See [`queue`](Self::queue) to send without waiting.
    ///
    /// Not cancel safe, as [`send`](Self::send): a future dropped part-way
    /// through its write leaves the connection unable to send.
    ///
    /// # Errors
    ///
    /// As [`send`](Self::send).
    pub async fn send_frame(&self, frame: &Frame) -> io::Result<()> {
        self.inner.send_frame(&frame.bytes).await
    }

    /// Queues a frame without waiting for it to be written: for a
    /// broadcast, a loop that queues one frame on every subscriber. The
    /// connection writes what is queued in the background.
    ///
    /// # Errors
    ///
    /// `GIONG-E1133` if the connection already has
    /// [`max_queued_bytes`](Config::max_queued_bytes) waiting (the peer
    /// reads too slowly: skip it or close it); `GIONG-E1129` once the
    /// connection is closing or closed.
    pub fn queue(&self, frame: &Frame) -> io::Result<()> {
        self.inner.queue(&frame.bytes)
    }

    /// Starts the closing handshake: sends a close frame with `code` and
    /// `reason` (cut to 123 bytes), and returns once it is written. `recv`
    /// then returns `Ok(None)` when the peer answers (messages it sent
    /// before its answer still come first), or after 5 seconds without
    /// one. Nothing more can be sent. Closing twice does nothing.
    ///
    /// Not cancel safe, as [`send`](Self::send): the close frame stays
    /// queued if the future is dropped, but one dropped part-way through
    /// writing it leaves the connection unable to send at all.
    ///
    /// # Panics
    ///
    /// If `code` may not be sent: use 1000-1003, 1007-1014 or 3000-4999.
    ///
    /// # Errors
    ///
    /// The transport's error.
    pub async fn close(&self, code: CloseCode, reason: &str) -> io::Result<()> {
        self.inner.close(code, reason).await
    }

    /// The peer's close frame, once it has arrived.
    pub fn close_frame(&self) -> Option<CloseFrame> {
        self.inner.peer_close()
    }

    /// The subprotocol agreed in the handshake, if any (see
    /// [`Config::protocols`]).
    pub fn protocol(&self) -> Option<&str> {
        self.inner.protocol()
    }

    /// The peer's address, if the transport has one.
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.inner.peer_addr()
    }

    /// Bytes queued and not yet written: how far the peer lags.
    pub fn queued_bytes(&self) -> usize {
        self.inner.queued_bytes()
    }

    /// Whether the connection can no longer send: closing, closed or
    /// failed.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }
}

/// The handler's future for the connection, boxed.
type OnOpen = Box<dyn FnOnce(WebSocket) -> Pin<Box<dyn Future<Output = ()>>>>;

/// What a `101` response carries to the server: the handshake's outcome
/// and the handler's code for the connection. Private, so that only
/// [`upgrade`] makes one.
pub(crate) struct Upgrade {
    pub(crate) accept: String,
    settings: Settings,
    protocol: Option<String>,
    deflate: Option<handshake::Deflate>,
    on_open: OnOpen,
}

/// Whether `req` asks to become a WebSocket (`GET` over HTTP/1.1 with
/// `Upgrade: websocket` and `Connection: Upgrade`), for a path that serves
/// both plain requests and WebSockets.
pub fn is_upgrade(req: &Request) -> bool {
    handshake::is_upgrade(req)
}

/// Answers an upgrade request: `101 Switching Protocols`, after which the
/// connection is a WebSocket and `on_open` runs with it, in a task of its
/// own. The connection closes when that future returns.
///
/// A request that is not a valid upgrade gets the response that says so,
/// with `GIONG-E1125` in its body: `400`, `426` (with
/// `Sec-WebSocket-Version: 13`) for another protocol version, or `403`
/// for a browser page from an origin `config` does not allow. Headers
/// added to the `101` (cookies) are sent with it.
///
/// Only over HTTP/1.1 for now: an HTTP/2 or HTTP/3 request gets `400`.
pub fn upgrade<F, Fut>(req: &Request, config: &Config, on_open: F) -> Response
where
    F: FnOnce(WebSocket) -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let agreed = match handshake::check(req, config) {
        Ok(agreed) => agreed,
        Err(refusal) => return refusal,
    };
    // The server runs it, or drops it unused, in a task that has nothing to
    // do with the handler's: under the capability grants that are in force
    // here.
    let grants = giong::companion::MadeUnder::new();
    let mut on_open = giong::companion::Kept::under(Some(on_open), grants.clone());
    let mut resp = Response::switching_protocols();
    if let Some(p) = &agreed.protocol {
        resp = resp.header("Sec-WebSocket-Protocol", p);
    }
    if let Some(d) = &agreed.deflate {
        resp = resp.header("Sec-WebSocket-Extensions", d.header());
    }
    resp.with_extension(Upgrade {
        accept: agreed.accept,
        settings: config.settings(),
        protocol: agreed.protocol,
        deflate: agreed.deflate,
        on_open: Box::new(move |ws| {
            let open = on_open.with(|f| (f.take().expect("a connection opens once"))(ws));
            Box::pin(grants.run(open))
        }),
    })
}

/// Runs an upgraded connection: `on_open`, then the end of the
/// connection. `input` is what arrived after the upgrade request; `hold`
/// is kept until the end (the connection's place under
/// `max_connections`).
pub(crate) fn serve<T: Transport, K>(
    stream: T,
    peer: Option<SocketAddr>,
    upgrade: Upgrade,
    input: Vec<u8>,
    hold: K,
) -> impl Future<Output = ()> {
    // Set up here rather than in the task, whose future then holds only
    // what lives as long as the connection: its every byte is paid for by
    // each open WebSocket.
    let Upgrade {
        settings,
        protocol,
        deflate,
        on_open,
        ..
    } = upgrade;
    let codec =
        deflate.map(|d| deflate::Codec::new(d.server_takeover, d.server_window, d.client_takeover));
    let inner = Rc::new(Inner::new(
        Io::from_transport(stream),
        true,
        settings,
        protocol,
        peer,
        codec,
        input,
    ));
    let ws = WebSocket {
        inner: inner.clone(),
    };
    let started = crate::server::catching(|| on_open(ws));
    async move {
        let panicked = match started {
            Ok(mut fut) => {
                std::future::poll_fn(
                    |cx| match crate::server::catching(|| fut.as_mut().poll(cx)) {
                        Ok(Poll::Pending) => Poll::Pending,
                        Ok(Poll::Ready(())) => Poll::Ready(false),
                        Err(()) => Poll::Ready(true),
                    },
                )
                .await
            }
            Err(()) => true,
        };
        // Boxed: needed once, at the end.
        Box::pin(inner.finish(panicked)).await;
        drop(hold);
    }
}

/// A client's `Sec-WebSocket-Key` and the `Sec-WebSocket-Accept` the
/// server must answer with.
#[cfg(feature = "client")]
pub(crate) fn client_key() -> (String, String) {
    let mut key = [0u8; 16];
    key[..8].copy_from_slice(&random_u64().to_ne_bytes());
    key[8..].copy_from_slice(&random_u64().to_ne_bytes());
    let key = sha1::base64(&key);
    let accept = sha1::accept_key(key.as_bytes());
    (key, accept)
}

/// What the server's `Sec-WebSocket-Extensions` agreed to, as
/// `(we keep our window, the server keeps its own)`; an error for an answer
/// the client must refuse (an extension not offered, a parameter it cannot
/// honour).
#[cfg(feature = "client")]
pub(crate) fn client_deflate<'a>(
    values: impl Iterator<Item = &'a [u8]>,
    offered: Compression,
) -> Result<Option<(bool, u8, bool)>, &'static str> {
    let exts = handshake::extensions(values);
    let Some((name, params)) = exts.first() else {
        return Ok(None);
    };
    if exts.len() > 1
        || !name.eq_ignore_ascii_case(b"permessage-deflate")
        || offered == Compression::Off
    {
        return Err("the server agreed to an extension that was not offered");
    }
    let Some(answer) = handshake::parse_offer(params) else {
        return Err("the server's permessage-deflate parameters are not valid");
    };
    // giong offers `client_max_window_bits`, so the server may limit our
    // window, but must then say to what.
    let window = match answer.client_max_window_bits {
        None => 15,
        Some(Some(bits)) => bits,
        Some(None) => return Err("the server's client_max_window_bits has no value"),
    };
    let ours = offered == Compression::Dedicated && !answer.client_no_context_takeover;
    Ok(Some((ours, window, !answer.server_no_context_takeover)))
}

/// A client's WebSocket over `io`, once the handshake is done.
#[cfg(feature = "client")]
pub(crate) fn open_client(
    io: Io,
    config: &Config,
    protocol: Option<String>,
    deflate: Option<(bool, u8, bool)>,
    input: Vec<u8>,
) -> WebSocket {
    let peer = match &io {
        Io::Tcp(s) => s.peer_addr().ok(),
        #[cfg(any(feature = "tls", feature = "client"))]
        Io::Tls(s) => s.tcp().peer_addr().ok(),
        _ => None,
    };
    let codec = deflate.map(|(ours, window, theirs)| deflate::Codec::new(ours, window, theirs));
    WebSocket {
        inner: Rc::new(Inner::new(
            io,
            false,
            config.settings(),
            protocol,
            peer,
            codec,
            input,
        )),
    }
}

/// A random number for masks and keys: SipHash, keyed from the operating
/// system's randomness once per thread, of a counter.
pub(crate) fn random_u64() -> u64 {
    thread_local! {
        static STATE: (std::collections::hash_map::RandomState, Cell<u64>) =
            (std::collections::hash_map::RandomState::new(), Cell::new(0));
    }
    STATE.with(|(keys, n)| {
        let i = n.get().wrapping_add(1);
        n.set(i);
        keys.hash_one(i)
    })
}

pub(crate) fn random_u32() -> u32 {
    random_u64() as u32
}
