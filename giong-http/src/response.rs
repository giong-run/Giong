//! The response a handler returns, and its wire format.

use std::any::Any;
use std::borrow::Cow;
use std::fmt::{self, Write as _};
use std::io;
use std::mem;
use std::rc::Rc;

use crate::body::{BodySender, StreamBody};
use crate::parse::{is_field_value, is_token_str};

/// A response body.
#[derive(Debug, Default)]
#[non_exhaustive]
pub enum Body {
    /// No body.
    #[default]
    Empty,
    /// Bytes that live for the whole program: no allocation, and from 32 KiB
    /// on they are sent from where they are, without a copy.
    Static(&'static [u8]),
    /// Owned bytes.
    Owned(Vec<u8>),
    /// A body written piece by piece as it is produced: see
    /// [`channel`](Self::channel).
    Stream(StreamBody),
    /// A range of an open file: see [`file`](Self::file). Over plain TCP
    /// and kernel TLS the kernel sends it straight from its page cache
    /// (`sendfile`); elsewhere it is read and written in pieces.
    File(FileBody),
}

/// A range of an open file as a response body: see [`Body::file`] and
/// [`Body::file_range`].
#[derive(Clone, Debug)]
pub struct FileBody {
    pub(crate) file: Rc<giong::fs::File>,
    pub(crate) offset: u64,
    pub(crate) len: u64,
}

impl FileBody {
    /// The file.
    pub fn file(&self) -> &giong::fs::File {
        &self.file
    }

    /// Where the range starts in the file.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// The length of the range in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// `true` if the range is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Body {
    /// A body that is written as it is produced, and the sender that
    /// produces it: for a body too large to hold (a file, an export) or not
    /// known in full when the response starts (server-sent events).
    ///
    /// ```no_run
    /// use giong_http::{Body, Request, Response};
    ///
    /// async fn events(_req: Request) -> Response {
    ///     let (tx, body) = Body::channel();
    ///     drop(giong::spawn(async move {
    ///         for n in 0.. {
    ///             let event = format!("data: tick {n}\n\n");
    ///             if tx.send(event).await.is_err() {
    ///                 break; // The client went away.
    ///             }
    ///             giong::time::sleep(std::time::Duration::from_secs(1)).await;
    ///         }
    ///     }));
    ///     Response::new(200)
    ///         .header("Content-Type", "text/event-stream")
    ///         .header("Cache-Control", "no-store")
    ///         .body(body)
    /// }
    /// ```
    ///
    /// The response goes out with `Transfer-Encoding: chunked`, its head as
    /// soon as the handler returns and each piece as soon as it is sent.
    /// Dropping the [`BodySender`] ends the body. An HTTP/1.0 client gets
    /// the body without a length, and the connection closes after it.
    ///
    /// The server waits for the producer without a time limit (an event
    /// stream may be quiet for a long time); each piece must be written
    /// within [`Server::write_timeout`](crate::Server::write_timeout). A
    /// client that goes away is noticed at the next write, and the sender's
    /// [`send`](BodySender::send) fails from then on.
    pub fn channel() -> (BodySender, Body) {
        let (tx, body) = crate::body::channel();
        (tx, Body::Stream(body))
    }

    /// The whole of an open file as the body, its length taken from the
    /// open file. The file is shared, so one open file can serve any number
    /// of responses at once (pass an `Rc<File>` to keep it open between
    /// requests).
    ///
    /// Over plain TCP and kernel TLS the server sends the file with
    /// `sendfile`: from the page cache, without copying it into the
    /// program; that is the fastest way to serve files over HTTPS (see
    /// giong-tls' kernel TLS). Over TLS in the process, it is read and
    /// encrypted in pieces of 256 KiB.
    ///
    /// ```no_run
    /// use giong_http::{Body, Request, Response};
    ///
    /// async fn report(_req: Request) -> Response {
    ///     let Ok(file) = giong::fs::File::open("report.pdf").await else {
    ///         return Response::new(404);
    ///     };
    ///     match Body::file(file) {
    ///         Ok(body) => Response::new(200).header("Content-Type", "application/pdf").body(body),
    ///         Err(_) => Response::new(500),
    ///     }
    /// }
    /// ```
    ///
    /// If the file is shorter than its announced length when it is sent
    /// (truncated in between), the connection is closed after what it had,
    /// since the client was promised more (`GIONG-E0201`). Replace files
    /// that are served by renaming a new file over them.
    pub fn file(file: impl Into<Rc<giong::fs::File>>) -> io::Result<Body> {
        let file = file.into();
        let len = file.len()?;
        Ok(Body::file_range(file, 0, len))
    }

    /// `len` bytes of an open file from `offset`, as for a range request.
    /// See [`file`](Self::file). Nothing is checked until the response is
    /// sent: then, if the file ends before `offset + len`, the connection
    /// is closed after what it had (over HTTP/2, the stream is reset).
    pub fn file_range(file: impl Into<Rc<giong::fs::File>>, offset: u64, len: u64) -> Body {
        Body::File(FileBody {
            file: file.into(),
            offset,
            len,
        })
    }

    /// The bytes of the body. Empty for a [`Stream`](Self::Stream) and a
    /// [`File`](Self::File), whose bytes are not in memory.
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Body::Empty | Body::Stream(_) | Body::File(_) => &[],
            Body::Static(bytes) => bytes,
            Body::Owned(bytes) => bytes,
        }
    }

    /// The length of the body in bytes: of its bytes, or of a file's range;
    /// 0 for a [`Stream`](Self::Stream).
    pub fn len(&self) -> usize {
        match self {
            Body::File(f) => usize::try_from(f.len).unwrap_or(usize::MAX),
            _ => self.as_bytes().len(),
        }
    }

    /// `true` if the body has no bytes. A [`Stream`](Self::Stream) is not
    /// empty: its bytes are not known yet.
    pub fn is_empty(&self) -> bool {
        !self.is_stream() && self.len() == 0
    }

    /// `true` for a body written as it is produced.
    pub fn is_stream(&self) -> bool {
        matches!(self, Body::Stream(_))
    }

    /// `true` for a range of a file.
    pub fn is_file(&self) -> bool {
        matches!(self, Body::File(_))
    }

    /// The bytes as a buffer the kernel can send from, without a copy.
    /// Empty for a stream and a file, which the server sends otherwise.
    pub(crate) fn into_cow(self) -> Cow<'static, [u8]> {
        match self {
            Body::Empty | Body::Stream(_) | Body::File(_) => Cow::Borrowed(&[]),
            Body::Static(bytes) => Cow::Borrowed(bytes),
            Body::Owned(bytes) => Cow::Owned(bytes),
        }
    }
}

impl From<&'static str> for Body {
    fn from(s: &'static str) -> Self {
        Body::Static(s.as_bytes())
    }
}

impl From<&'static [u8]> for Body {
    fn from(s: &'static [u8]) -> Self {
        Body::Static(s)
    }
}

impl From<String> for Body {
    fn from(s: String) -> Self {
        Body::Owned(s.into_bytes())
    }
}

impl From<Vec<u8>> for Body {
    fn from(v: Vec<u8>) -> Self {
        Body::Owned(v)
    }
}

/// An HTTP response.
///
/// ```
/// use giong_http::Response;
///
/// let ok = Response::json(r#"{"ok":true}"#);
/// let missing = Response::new(404).header("Cache-Control", "no-store").body("not found");
/// # let _ = (ok, missing);
/// ```
#[derive(Debug)]
pub struct Response {
    status: u16,
    /// Extra header lines, already in wire format. Borrowed while they are
    /// a constant line (`Content-Type` of [`json`](Self::json) and
    /// [`text`](Self::text)), so that such a response allocates nothing for
    /// its headers.
    headers: Cow<'static, [u8]>,
    body: Body,
    extensions: Extensions,
}

/// The error of [`Response::try_new`] and [`Response::try_header`].
fn invalid(message: String, fix: &'static str) -> giong::error::Error {
    giong::error::Error::new(giong::error::Code::HttpInvalidResponse, message, fix)
}

/// Values attached to a response for the code around the handler; never
/// sent.
#[derive(Default)]
struct Extensions(Vec<Box<dyn Any>>);

impl fmt::Debug for Extensions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} extension(s)", self.0.len())
    }
}

impl Response {
    /// A response with the given status code and no body.
    ///
    /// # Panics
    ///
    /// Panics if `status` is not in `200..=599`. Interim (1xx) responses are
    /// sent by the server itself. For a status that comes from outside the
    /// program (a backend's answer, a setting), use
    /// [`try_new`](Self::try_new), which returns an error instead.
    pub fn new(status: u16) -> Self {
        assert!(
            (200..=599).contains(&status),
            "giong-http: invalid status code {status}"
        );
        Self::with_status(status)
    }

    /// Like [`new`](Self::new), but a status outside `200..=599` is an
    /// error instead of a panic.
    ///
    /// ```
    /// use giong_http::Response;
    ///
    /// assert_eq!(Response::try_new(404).unwrap().status(), 404);
    /// assert!(Response::try_new(103).is_err());
    /// ```
    ///
    /// # Errors
    ///
    /// An error with the code `GIONG-E1119`
    /// ([`Code::HttpInvalidResponse`](giong::error::Code::HttpInvalidResponse))
    /// if `status` is not in `200..=599`.
    pub fn try_new(status: u16) -> Result<Self, giong::error::Error> {
        if !(200..=599).contains(&status) {
            return Err(invalid(
                format!("{status} is not a status a handler can answer with"),
                "answer with a status from 200 to 599; interim (1xx) responses are sent by \
                 the server itself",
            ));
        }
        Ok(Self::with_status(status))
    }

    fn with_status(status: u16) -> Self {
        Self {
            status,
            headers: Cow::Borrowed(b""),
            body: Body::Empty,
            extensions: Extensions::default(),
        }
    }

    /// `101 Switching Protocols`, for `websocket::upgrade` only: the
    /// server writes its head itself (see `write_upgrade_head`).
    #[cfg(feature = "websocket")]
    pub(crate) fn switching_protocols() -> Self {
        Self::with_status(101)
    }

    /// Takes out the extension of type `T`, if attached.
    #[cfg(feature = "websocket")]
    pub(crate) fn take_extension<T: 'static>(&mut self) -> Option<Box<T>> {
        let list = &mut self.extensions.0;
        let at = list.iter().position(|v| v.is::<T>())?;
        list.swap_remove(at).downcast().ok()
    }

    /// Writes the head of a `101` that turns the connection into a
    /// WebSocket: the handshake's headers, then those the handler added.
    #[cfg(feature = "websocket")]
    pub(crate) fn write_upgrade_head(&self, out: &mut Vec<u8>, accept: &str) {
        out.extend_from_slice(
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Accept: ",
        );
        out.extend_from_slice(accept.as_bytes());
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&self.headers);
        out.extend_from_slice(b"\r\n");
    }

    /// `200 OK` with a `text/plain; charset=utf-8` body.
    pub fn text(body: impl Into<Body>) -> Self {
        let mut resp = Self::with_status(200);
        resp.push_line(b"Content-Type: text/plain; charset=utf-8\r\n");
        resp.body(body)
    }

    /// `200 OK` with an `application/json` body.
    ///
    /// The body is sent as given: bytes that are already JSON. To turn a
    /// value into JSON, use a serializer (giong-web's `json` does it with
    /// serde) rather than writing JSON by hand.
    pub fn json(body: impl Into<Body>) -> Self {
        let mut resp = Self::with_status(200);
        resp.push_line(b"Content-Type: application/json\r\n");
        resp.body(body)
    }

    /// Sends the client to `location`: a path (`/orders/7`) or a URL.
    ///
    /// | `status` | |
    /// |---|---|
    /// | `303` | "see there", with a `GET`: the answer to a form, so that reloading the page does not send it again |
    /// | `302`, `307` | for now; the client keeps using this URL. `307` repeats the method and the body, `302` in practice turns `POST` into `GET` |
    /// | `301`, `308` | for good: browsers remember it, and stop asking this URL. `308` repeats the method and the body |
    ///
    /// ```
    /// use giong_http::Response;
    ///
    /// let response = Response::redirect(303, "/orders/7");
    /// assert_eq!(response.get_header("location"), Some("/orders/7"));
    /// ```
    ///
    /// What cannot stand in a URL (a space, a control character, a `\`, a
    /// letter that is not ASCII) is percent-encoded, so no `location` can
    /// panic or start a header of its own. **Where** it leads is not
    /// checked: a `location` from the request, such as `?next=/orders`, can
    /// name another site. Take it only when it starts with one `/`:
    ///
    /// ```
    /// # use giong_http::Response;
    /// fn go_on(next: &str) -> Response {
    ///     let here = next.starts_with('/') && !next.starts_with("//");
    ///     Response::redirect(303, if here { next } else { "/" })
    /// }
    /// assert_eq!(go_on("/orders").get_header("location"), Some("/orders"));
    /// assert_eq!(go_on("//evil.example").get_header("location"), Some("/"));
    /// // Browsers read a `\` as a `/`; encoded, it is part of a name.
    /// assert_eq!(go_on("/\\evil.example").get_header("location"), Some("/%5Cevil.example"));
    /// ```
    ///
    /// # Panics
    ///
    /// Panics if `status` is not one of the five above.
    #[track_caller]
    pub fn redirect(status: u16, location: impl AsRef<str>) -> Self {
        assert!(
            matches!(status, 301 | 302 | 303 | 307 | 308),
            "giong-http: {status} does not redirect; use 303, 302, 307, 301 or 308"
        );
        let mut resp = Self::with_status(status);
        resp.push_header("Location", &in_a_url(location.as_ref()));
        resp
    }

    /// Adds a header field.
    ///
    /// `Content-Length`, `Transfer-Encoding`, `Connection` and `Date` are
    /// managed by the server; setting them here is ignored.
    ///
    /// # Panics
    ///
    /// Panics if `name` is not a valid header name or `value` contains control
    /// characters. Building headers from untrusted input without checking it
    /// would otherwise allow response splitting. For a value that comes from
    /// the request or from anywhere else outside the program (a redirect
    /// target from a decoded query parameter, a file name in
    /// `Content-Disposition`), use [`try_header`](Self::try_header), which
    /// returns an error to answer instead of panicking in the handler.
    pub fn header(mut self, name: &str, value: impl AsRef<str>) -> Self {
        let value = value.as_ref();
        assert!(
            is_token_str(name.as_bytes()),
            "giong-http: invalid header name {name:?}"
        );
        assert!(
            is_field_value(value.as_bytes()),
            "giong-http: invalid value for header {name}: {value:?}"
        );
        self.push_header(name, value);
        self
    }

    /// Like [`header`](Self::header), but an invalid name or value is an
    /// error instead of a panic: for values that come from the request or
    /// from anywhere else outside the program.
    ///
    /// ```
    /// use giong_http::Response;
    ///
    /// // A file name from a decoded query parameter, say, with a line break
    /// // in it that would start a header of its own.
    /// let name = "report.pdf\r\nSet-Cookie: session=stolen";
    /// let disposition = format!("attachment; filename=\"{name}\"");
    /// let response = match Response::new(200).try_header("Content-Disposition", disposition) {
    ///     Ok(response) => response.body("..."),
    ///     Err(_) => Response::new(400).body("invalid file name"),
    /// };
    /// assert_eq!(response.status(), 400);
    /// ```
    ///
    /// # Errors
    ///
    /// An error with the code `GIONG-E1119`
    /// ([`Code::HttpInvalidResponse`](giong::error::Code::HttpInvalidResponse))
    /// if `name` is not a token or `value` has a control character other
    /// than a tab (CR and LF included). The message names the header and
    /// where the bad byte is, without repeating the value.
    pub fn try_header(
        mut self,
        name: &str,
        value: impl AsRef<str>,
    ) -> Result<Self, giong::error::Error> {
        let value = value.as_ref();
        if !is_token_str(name.as_bytes()) {
            return Err(invalid(
                format!("{name:?} is not a valid header name"),
                "a header name is a token: letters, digits and !#$%&'*+-.^_`|~, without \
                 spaces or a colon",
            ));
        }
        if let Some(at) = value
            .bytes()
            .position(|b| b != b'\t' && (b < 0x20 || b == 0x7f))
        {
            return Err(invalid(
                format!(
                    "the value for the header {name} has the control character {:#04x} at \
                     byte {at}",
                    value.as_bytes()[at]
                ),
                "check values that come from the request or from outside the program before \
                 putting them in a header (a line break would start a header of its own), \
                 and answer 400 when they are not valid",
            ));
        }
        debug_assert!(is_field_value(value.as_bytes()));
        self.push_header(name, value);
        Ok(self)
    }

    /// Adds a header that has been checked, unless the server manages it.
    fn push_header(&mut self, name: &str, value: &str) {
        let managed = ["content-length", "transfer-encoding", "connection", "date"];
        if !managed.iter().any(|m| name.eq_ignore_ascii_case(m)) {
            let value = value.trim();
            // One allocation for the field: four `extend`s into an empty
            // buffer grow it three times.
            let headers = self.headers_mut(name.len() + value.len() + 4);
            headers.extend_from_slice(name.as_bytes());
            headers.extend_from_slice(b": ");
            headers.extend_from_slice(value.as_bytes());
            headers.extend_from_slice(b"\r\n");
        }
    }

    /// Adds a constant header line, valid and ending in CRLF: kept borrowed
    /// when it is the first.
    fn push_line(&mut self, line: &'static [u8]) {
        debug_assert!(line.ends_with(b"\r\n"));
        if self.headers.is_empty() {
            self.headers = Cow::Borrowed(line);
        } else {
            self.headers_mut(line.len()).extend_from_slice(line);
        }
    }

    /// The header lines, owned, with room for `more` bytes.
    fn headers_mut(&mut self, more: usize) -> &mut Vec<u8> {
        if let Cow::Borrowed(lines) = self.headers {
            let mut owned = Vec::with_capacity(lines.len() + more);
            owned.extend_from_slice(lines);
            self.headers = Cow::Owned(owned);
        }
        let headers = self.headers.to_mut();
        headers.reserve(more);
        headers
    }

    /// Sets the body.
    pub fn body(mut self, body: impl Into<Body>) -> Self {
        self.body = body.into();
        self
    }

    /// The status code.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// The header fields added with [`header`](Self::header), in order.
    /// Those the server manages (`Content-Length`, `Date`, ...) are not
    /// among them.
    pub fn headers(&self) -> impl Iterator<Item = (&str, &str)> {
        // Written by `header` only: a token, ": ", a value without CR or LF.
        std::str::from_utf8(&self.headers)
            .unwrap_or("")
            .split_terminator("\r\n")
            .filter_map(|line| line.split_once(": "))
    }

    /// The header fields as bytes, as [`headers`](Self::headers) gives them,
    /// for the HTTP/2 and HTTP/3 servers to encode with every response: no
    /// UTF-8 check and no substring search, as `header` wrote each line (a
    /// token, which has no `:`, then `": "`, then a value without CR or LF).
    pub(crate) fn header_fields(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        let mut rest = &self.headers[..];
        std::iter::from_fn(move || loop {
            if rest.is_empty() {
                return None;
            }
            let end = rest.iter().position(|&b| b == b'\r').unwrap_or(rest.len());
            let line = &rest[..end];
            rest = rest.get(end + 2..).unwrap_or_default();
            if let Some(colon) = line.iter().position(|&b| b == b':') {
                return Some((&line[..colon], line.get(colon + 2..).unwrap_or_default()));
            }
        })
    }

    /// The first value of the header field `name` (case-insensitive), as
    /// added with [`header`](Self::header).
    pub fn get_header(&self, name: &str) -> Option<&str> {
        self.headers()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }

    /// Removes every header field named `name` (case-insensitive).
    pub fn remove_header(mut self, name: &str) -> Self {
        if self.get_header(name).is_none() {
            return self;
        }
        let mut kept = Vec::with_capacity(self.headers.len());
        for (n, value) in self.headers() {
            if !n.eq_ignore_ascii_case(name) {
                kept.extend_from_slice(n.as_bytes());
                kept.extend_from_slice(b": ");
                kept.extend_from_slice(value.as_bytes());
                kept.extend_from_slice(b"\r\n");
            }
        }
        self.headers = Cow::Owned(kept);
        self
    }

    /// The body's bytes. Empty for a body written as it is produced (see
    /// [`is_streaming`](Self::is_streaming)) and for a file
    /// ([`Body::file`]), whose bytes are not in memory.
    pub fn body_bytes(&self) -> &[u8] {
        self.body.as_bytes()
    }

    /// `true` if the body is written as it is produced
    /// ([`Body::channel`]): its bytes are not known yet, so code around the
    /// handler (compression, an access log) should leave it alone.
    pub fn is_streaming(&self) -> bool {
        self.body.is_stream()
    }

    /// `true` if the body is a range of a file ([`Body::file`]): its length
    /// is known, its bytes are not in memory.
    pub fn body_is_file(&self) -> bool {
        self.body.is_file()
    }

    /// Takes the body out, leaving the response without one.
    pub fn take_body(&mut self) -> Body {
        mem::take(&mut self.body)
    }

    /// Attaches `value`, replacing a value of the same type attached before.
    ///
    /// Extensions are never sent. They carry information from a handler to
    /// the code that wraps it, such as the error a framework turned into
    /// this response, for its access log to report.
    pub fn with_extension<T: 'static>(mut self, value: T) -> Self {
        let list = &mut self.extensions.0;
        match list.iter_mut().find(|v| v.is::<T>()) {
            Some(slot) => *slot = Box::new(value),
            None => list.push(Box::new(value)),
        }
        self
    }

    /// The value of type `T` attached with
    /// [`with_extension`](Self::with_extension), if any.
    pub fn extension<T: 'static>(&self) -> Option<&T> {
        self.extensions.0.iter().find_map(|v| v.downcast_ref())
    }

    /// Appends the response in wire format to `out`.
    pub(crate) fn write_to(&self, out: &mut Vec<u8>, minor: u8, keep_alive: bool, head_only: bool) {
        let body = self.body.as_bytes();
        out.reserve(128 + self.headers.len() + body.len());
        self.write_head(out, minor, keep_alive);
        if self.sends_body(head_only) {
            out.extend_from_slice(body);
        }
    }

    /// `true` if the body goes on the wire: not for `HEAD`, 204 or 304.
    pub(crate) fn sends_body(&self, head_only: bool) -> bool {
        !head_only && !self.bodiless()
    }

    /// 204 and 304 never carry a body, so they get no length either.
    fn bodiless(&self) -> bool {
        matches!(self.status, 204 | 304)
    }

    /// The length of the body in bytes, as `Content-Length` gives it: of
    /// its bytes, or of a file's range; 0 for a streamed body.
    pub fn body_len(&self) -> usize {
        self.body.len()
    }

    /// Appends the status line and the header fields, up to and including the
    /// blank line, to `out`. A streamed body gets `Transfer-Encoding:
    /// chunked` over HTTP/1.1, and no length over HTTP/1.0 (the caller then
    /// closes the connection after it).
    pub(crate) fn write_head(&self, out: &mut Vec<u8>, minor: u8, keep_alive: bool) {
        out.reserve(128 + self.headers.len());
        match (self.status, minor) {
            // Most answers, in one copy.
            (200, 1) => out.extend_from_slice(b"HTTP/1.1 200 OK\r\nDate: "),
            _ => {
                out.extend_from_slice(if minor == 0 {
                    b"HTTP/1.0 "
                } else {
                    b"HTTP/1.1 "
                });
                push_number(out, self.status as usize);
                out.push(b' ');
                out.extend_from_slice(reason(self.status).as_bytes());
                out.extend_from_slice(b"\r\nDate: ");
            }
        }
        out.extend_from_slice(&crate::date::now());
        out.extend_from_slice(b"\r\n");
        match (self.bodiless(), self.body.is_stream()) {
            (true, _) => {}
            (false, false) => {
                out.extend_from_slice(b"Content-Length: ");
                push_number(out, self.body_len());
                out.extend_from_slice(b"\r\n");
            }
            (false, true) if minor == 1 => {
                out.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
            }
            (false, true) => {}
        }
        out.extend_from_slice(&self.headers);
        if !keep_alive {
            out.extend_from_slice(b"Connection: close\r\n");
        } else if minor == 0 {
            out.extend_from_slice(b"Connection: keep-alive\r\n");
        }
        out.extend_from_slice(b"\r\n");
    }
}

/// `url` with the bytes that no URL has percent-encoded. A `%` stays: it
/// may start an escape already.
fn in_a_url(url: &str) -> Cow<'_, str> {
    let fits = |b: u8| {
        b.is_ascii_graphic()
            && !matches!(
                b,
                b'"' | b'<' | b'>' | b'\\' | b'^' | b'`' | b'{' | b'|' | b'}'
            )
    };
    if url.bytes().all(fits) {
        return Cow::Borrowed(url);
    }
    let mut out = String::with_capacity(url.len() + 16);
    for b in url.bytes() {
        if fits(b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    Cow::Owned(out)
}

pub(crate) fn push_number(out: &mut Vec<u8>, mut n: usize) {
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[at..]);
}

/// The reason phrase for a status code, as the server sends it: `"Not Found"`
/// for 404. Codes without a phrase of their own get their class's: `"Client
/// Error"` for 499.
pub fn reason_phrase(status: u16) -> &'static str {
    reason(status)
}

pub(crate) fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        417 => "Expectation Failed",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        _ => match status / 100 {
            2 => "OK",
            3 => "Redirection",
            4 => "Client Error",
            _ => "Server Error",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(resp: &Response, minor: u8, keep_alive: bool, head_only: bool) -> String {
        let mut out = Vec::new();
        resp.write_to(&mut out, minor, keep_alive, head_only);
        let text = String::from_utf8(out).unwrap();
        // The date changes; check its shape and cut it out.
        let start = text.find("Date: ").unwrap();
        let end = start + text[start..].find("\r\n").unwrap() + 2;
        assert_eq!(end - start, 6 + 29 + 2);
        format!("{}{}", &text[..start], &text[end..])
    }

    #[test]
    fn serialises_status_headers_and_body() {
        let resp = Response::json(r#"{"a":1}"#).header("X-Id", " 7 ");
        assert_eq!(
            wire(&resp, 1, true, false),
            "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nContent-Type: application/json\r\nX-Id: 7\r\n\r\n{\"a\":1}"
        );
        assert_eq!(
            wire(&Response::new(404), 1, false, false),
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        assert_eq!(
            wire(&Response::text(vec![b'x'; 12345]), 0, true, true),
            "HTTP/1.0 200 OK\r\nContent-Length: 12345\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: keep-alive\r\n\r\n"
        );
        assert_eq!(
            wire(&Response::new(204).body("ignored"), 1, true, false),
            "HTTP/1.1 204 No Content\r\n\r\n"
        );
        assert_eq!(
            wire(&Response::new(599), 1, true, false),
            "HTTP/1.1 599 Server Error\r\nContent-Length: 0\r\n\r\n"
        );
    }

    #[test]
    fn a_constant_content_type_is_borrowed_until_another_header_is_added() {
        let resp = Response::json("{}");
        assert!(matches!(resp.headers, Cow::Borrowed(_)));
        assert_eq!(resp.get_header("content-type"), Some("application/json"));
        assert_eq!(
            resp.header_fields().collect::<Vec<_>>(),
            [(&b"Content-Type"[..], &b"application/json"[..])]
        );
        let resp = resp.header("X-A", "1");
        assert!(matches!(resp.headers, Cow::Owned(_)));
        assert_eq!(
            resp.headers().collect::<Vec<_>>(),
            [("Content-Type", "application/json"), ("X-A", "1")]
        );
        let resp = resp.remove_header("Content-Type");
        assert_eq!(resp.headers().collect::<Vec<_>>(), [("X-A", "1")]);
        let resp = Response::text("x")
            .remove_header("content-type")
            .header("Content-Type", "text/html");
        assert_eq!(
            resp.headers().collect::<Vec<_>>(),
            [("Content-Type", "text/html")]
        );
    }

    #[test]
    fn managed_headers_cannot_be_overridden() {
        let resp = Response::new(200)
            .header("content-length", "999")
            .header("Connection", "keep-alive")
            .header("Transfer-Encoding", "chunked")
            .header("Date", "yesterday")
            .body("ok");
        assert_eq!(
            wire(&resp, 1, true, false),
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"
        );
    }

    #[test]
    fn headers_can_be_read_back_and_removed() {
        let resp = Response::new(200)
            .header("ETag", "\"v1\"")
            .header("Vary", "Origin")
            .header("vary", "Accept-Encoding")
            .header("Content-Length", "5");
        assert_eq!(resp.get_header("etag"), Some("\"v1\""));
        assert_eq!(resp.get_header("VARY"), Some("Origin"));
        assert_eq!(resp.get_header("Content-Length"), None);
        let names: Vec<_> = resp.headers().collect();
        assert_eq!(
            names,
            [
                ("ETag", "\"v1\""),
                ("Vary", "Origin"),
                ("vary", "Accept-Encoding")
            ]
        );
        let resp = resp.remove_header("Vary").remove_header("missing");
        assert_eq!(resp.headers().collect::<Vec<_>>(), [("ETag", "\"v1\"")]);
        assert_eq!(
            wire(&resp, 1, true, false),
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nETag: \"v1\"\r\n\r\n"
        );
    }

    #[test]
    fn extensions_are_kept_by_type_and_never_sent() {
        #[derive(Debug, PartialEq)]
        struct Cause(&'static str);
        let resp = Response::text("x")
            .with_extension(Cause("first"))
            .with_extension(7u32)
            .with_extension(Cause("second"));
        assert_eq!(resp.extension::<Cause>(), Some(&Cause("second")));
        assert_eq!(resp.extension::<u32>(), Some(&7));
        assert_eq!(resp.extension::<String>(), None);
        assert!(!wire(&resp, 1, true, false).contains("second"));
    }

    #[test]
    fn the_body_can_be_read_and_taken() {
        let mut resp = Response::text("hello");
        assert_eq!(resp.body_bytes(), b"hello");
        let body = resp.take_body();
        assert_eq!(
            (body.as_bytes(), body.len(), body.is_empty()),
            (&b"hello"[..], 5, false)
        );
        assert!(resp.body_bytes().is_empty());
    }

    #[test]
    fn a_streamed_body_is_chunked_over_http_1_1_and_unframed_over_1_0() {
        let (tx, body) = Body::channel();
        assert!(body.is_stream() && !body.is_empty() && body.as_bytes().is_empty());
        let resp = Response::new(200)
            .header("Content-Type", "text/plain")
            .body(body);
        assert!(resp.is_streaming() && resp.body_bytes().is_empty());
        assert_eq!(
            wire(&resp, 1, true, false),
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: text/plain\r\n\r\n"
        );
        assert_eq!(
            wire(&resp, 0, false, false),
            "HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n"
        );
        let resp = Response::new(304).body(Body::channel().1);
        assert_eq!(
            wire(&resp, 1, true, false),
            "HTTP/1.1 304 Not Modified\r\n\r\n"
        );
        assert!(!tx.is_closed());
    }

    #[test]
    #[should_panic(expected = "invalid value for header")]
    fn header_values_cannot_split_the_response() {
        let _ = Response::new(200).header("X-User", "a\r\nSet-Cookie: stolen=1");
    }

    #[test]
    #[should_panic(expected = "invalid header name")]
    fn header_names_must_be_tokens() {
        let _ = Response::new(200).header("Bad Name", "1");
    }

    #[test]
    #[should_panic(expected = "invalid status code")]
    fn interim_status_codes_are_rejected() {
        let _ = Response::new(100);
    }

    #[test]
    fn the_fallible_builders_return_errors_where_the_others_panic() {
        use giong::error::Code;

        let resp = Response::try_new(302)
            .unwrap()
            .try_header("Location", " /next ")
            .unwrap()
            .try_header("Content-Length", "99")
            .unwrap();
        assert_eq!(resp.status(), 302);
        // Trimmed, and the managed header ignored, as `header` does.
        assert_eq!(resp.headers().collect::<Vec<_>>(), [("Location", "/next")]);

        for status in [0, 100, 101, 199, 600, 1000] {
            let e = Response::try_new(status).unwrap_err();
            assert_eq!(e.code(), Code::HttpInvalidResponse);
            assert!(e.message().contains(&status.to_string()), "{e}");
        }
        for (name, value, says) in [
            ("Location", "/a\r\nSet-Cookie: x=1", "0x0d at byte 2"),
            ("X-Name", "a\nb", "0x0a at byte 1"),
            ("X-Name", "a\0b", "0x00 at byte 1"),
            ("X-Name", "a\x7fb", "0x7f at byte 1"),
            ("Bad Name", "1", "\"Bad Name\" is not a valid header name"),
            ("", "1", "\"\" is not a valid header name"),
            ("X:Y", "1", "is not a valid header name"),
        ] {
            let e = Response::new(200).try_header(name, value).unwrap_err();
            assert_eq!(e.code(), Code::HttpInvalidResponse, "{name:?}");
            assert!(e.message().contains(says), "{e}");
            assert!(!e.message().contains("Set-Cookie"), "{e}");
            let io: std::io::Error = e.into();
            assert_eq!(io.kind(), std::io::ErrorKind::InvalidInput);
            assert_eq!(giong::error::code(&io), Some(Code::HttpInvalidResponse));
        }
        // What `header` accepts, `try_header` accepts.
        let resp = Response::new(200)
            .try_header("X-Tab", "a\tb")
            .unwrap()
            .try_header("X-Text", "café")
            .unwrap();
        assert_eq!(resp.get_header("x-text"), Some("café"));
    }

    #[test]
    fn a_redirect_goes_where_it_says_and_nowhere_else() {
        let to = |location: &str| {
            let resp = Response::redirect(303, location);
            assert_eq!(resp.headers().count(), 1, "{location:?}");
            resp.get_header("location").unwrap().to_string()
        };
        for as_it_is in [
            "/",
            "/a%20b?q=1&r=%2F#x",
            "https://example.com/[a]",
            "../up",
        ] {
            assert_eq!(to(as_it_is), as_it_is);
        }
        assert_eq!(to("/a b"), "/a%20b");
        assert_eq!(to("/caf\u{e9}"), "/caf%C3%A9");
        assert_eq!(to("/\r\nSet-Cookie: a=b"), "/%0D%0ASet-Cookie:%20a=b");
        // Browsers drop a tab and read a backslash as a slash: both would
        // make another host of what follows.
        assert_eq!(to("/\t/evil.example"), "/%09/evil.example");
        assert_eq!(to("/\\evil.example"), "/%5Cevil.example");
        assert_eq!(to(" //evil.example"), "%20//evil.example");
    }

    #[test]
    fn only_a_redirect_redirects() {
        for status in 200..600 {
            let made = std::panic::catch_unwind(|| Response::redirect(status, "/")).is_ok();
            let redirects = [301, 302, 303, 307, 308].contains(&status);
            assert_eq!(made, redirects, "{status}");
        }
    }

    #[test]
    fn header_fields_are_the_headers_as_bytes() {
        let resp = Response::new(200)
            .header("X-A", "1: two")
            .header("Set-Cookie", "a=b; Path=/")
            .header("X-Empty", "")
            .header("Content-Length", "5");
        let fields: Vec<_> = resp.header_fields().collect();
        let text: Vec<_> = resp
            .headers()
            .map(|(n, v)| (n.as_bytes(), v.as_bytes()))
            .collect();
        assert_eq!(fields, text);
        assert_eq!(fields.len(), 3);
        assert!(Response::new(204).header_fields().next().is_none());
    }
}
