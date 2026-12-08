//! `multipart/form-data` bodies (RFC 7578): file uploads and forms.
//!
//! [`Req::multipart`](crate::Req::multipart) reads the body one part at a
//! time, and each part's data as it arrives, so an upload is never held in
//! memory whole: on a route of a router with
//! [`Router::stream_bodies`](crate::Router::stream_bodies), the data comes
//! off the connection as the handler asks for it; on other routes, from the
//! body already received. Every size is bounded by [`MultipartLimits`].
//!
//! ```no_run
//! use giong_web::{Error, Req, Response};
//!
//! async fn upload(req: Req) -> Result<Response, Error> {
//!     let mut form = req.multipart()?;
//!     let mut saved = 0u64;
//!     while let Some(mut field) = form.next_field().await? {
//!         match field.file_name() {
//!             Some(name) => {
//!                 let name = name.to_owned();
//!                 while let Some(chunk) = field.chunk().await? {
//!                     saved += chunk.len() as u64; // write `chunk` to storage under `name`
//!                 }
//!                 let _ = name;
//!             }
//!             None => {
//!                 let _value = field.text().await?;
//!             }
//!         }
//!     }
//!     Ok(Response::text(format!("saved {saved} bytes")))
//! }
//! ```

use std::fmt;

use giong::error::Code;

use crate::{Error, Req};

/// The most bytes a boundary may have (RFC 2046).
const MAX_BOUNDARY: usize = 70;

/// The most bytes of preamble (before the first boundary) and of
/// whitespace after a boundary that are skipped. Browsers send none.
const MAX_SKIPPED: usize = 8 * 1024;

/// How much of a body received whole is given to the parser at a time.
const MEMORY_PIECE: usize = 64 * 1024;

/// The most header fields one part may have.
const MAX_PART_HEADERS: usize = 16;

/// Limits on a `multipart/form-data` body: see
/// [`Req::multipart_with`](crate::Req::multipart_with). A body past one is
/// refused with `413` and `GIONG-E1215`.
#[derive(Clone, Copy, Debug)]
pub struct MultipartLimits {
    max_parts: usize,
    max_field_bytes: u64,
    max_file_bytes: u64,
    max_header_bytes: usize,
}

impl Default for MultipartLimits {
    fn default() -> Self {
        Self::new()
    }
}

impl MultipartLimits {
    /// The defaults: at most 1,000 parts, 1 MiB for a field that is not a
    /// file, files bounded only by the route's body limit (the server's
    /// `max_body_size`, or the limit of [`stream_bodies`](crate::Router::stream_bodies)),
    /// and 8 KiB of header fields per part.
    pub const fn new() -> Self {
        Self {
            max_parts: 1000,
            max_field_bytes: 1024 * 1024,
            max_file_bytes: u64::MAX,
            max_header_bytes: 8 * 1024,
        }
    }

    /// The most parts (fields and files together).
    pub const fn max_parts(mut self, n: usize) -> Self {
        self.max_parts = n;
        self
    }

    /// The most bytes of data in a part without a file name (a form field).
    pub const fn max_field_bytes(mut self, n: u64) -> Self {
        self.max_field_bytes = n;
        self
    }

    /// The most bytes of data in a part with a file name (an upload).
    pub const fn max_file_bytes(mut self, n: u64) -> Self {
        self.max_file_bytes = n;
        self
    }

    /// The most bytes of header fields in one part.
    pub const fn max_header_bytes(mut self, n: usize) -> Self {
        self.max_header_bytes = n;
        self
    }
}

/// What went wrong, before it becomes an [`Error`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Problem {
    /// Malformed: `400`, `GIONG-E1214`.
    Malformed(String),
    /// Past a limit: `413`, `GIONG-E1215`.
    TooLarge(String),
    /// Not a form at all: `415`, `GIONG-E1208`.
    NotMultipart(String),
}

impl Problem {
    fn into_error(self) -> Error {
        match self {
            Problem::Malformed(why) => Error::coded(400, Code::WebBadMultipart, why),
            Problem::TooLarge(why) => Error::coded(413, Code::WebMultipartTooLarge, why),
            Problem::NotMultipart(why) => Error::coded(415, Code::WebUnsupportedMediaType, why),
        }
    }
}

/// The boundary in a `Content-Type` of `multipart/form-data`, checked.
pub(crate) fn boundary_of(content_type: &str) -> Result<String, Problem> {
    let mut params = content_type.split(';');
    let media = params.next().unwrap_or("").trim();
    if !media.eq_ignore_ascii_case("multipart/form-data") {
        return Err(Problem::NotMultipart(format!(
            "Content-Type is {media:?}; a form upload is multipart/form-data"
        )));
    }
    let mut found = None;
    for param in params {
        let Some((name, value)) = param.split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("boundary") {
            continue;
        }
        let value = value.trim();
        let value = match value.strip_prefix('"') {
            Some(rest) => rest.strip_suffix('"').ok_or_else(|| {
                Problem::Malformed("the boundary parameter has an unclosed quote".into())
            })?,
            None => value,
        };
        if found.replace(value).is_some() {
            return Err(Problem::Malformed(
                "Content-Type has two boundary parameters".into(),
            ));
        }
    }
    let boundary =
        found.ok_or_else(|| Problem::Malformed("Content-Type has no boundary parameter".into()))?;
    // RFC 2046: 1 to 70 of these, not ending in a space.
    let bchar = |c: char| c.is_ascii_alphanumeric() || "'()+_,-./:=? ".contains(c);
    if boundary.is_empty()
        || boundary.len() > MAX_BOUNDARY
        || !boundary.chars().all(bchar)
        || boundary.ends_with(' ')
    {
        return Err(Problem::Malformed(format!(
            "{boundary:?} is not a valid multipart boundary (1 to 70 letters, digits and \
             '()+_,-./:=? , not ending in a space)"
        )));
    }
    Ok(boundary.to_owned())
}

// ------------------------------------------------------------------ parser

/// What the parser found next.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// A part begins, with these headers.
    Part(PartHead),
    /// Data of the current part.
    Data(Vec<u8>),
    /// The current part ended.
    PartEnd,
    /// The closing boundary: the form is complete.
    Done,
}

/// A part's header fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PartHead {
    pub(crate) name: String,
    pub(crate) file_name: Option<String>,
    pub(crate) content_type: Option<String>,
    /// Every header field, names in lower case.
    pub(crate) headers: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Before the first boundary.
    Preamble,
    /// Right after a boundary: `--` (the end), or padding and CRLF.
    AfterBoundary,
    /// In a part's header fields.
    Headers,
    /// In a part's data.
    Data,
    /// After the closing boundary: the rest is ignored.
    Epilogue,
}

/// A `multipart/form-data` parser that takes the body in pieces of any
/// size and hands back [`Event`]s: no I/O, so the same code reads a body
/// in memory and one off the network, and fuzzes.
pub(crate) struct Parser {
    /// `\r\n--` and the boundary: what ends a part's data. The first
    /// boundary comes without the line break before it, so the parser
    /// starts with a `\r\n` of its own in front of the body.
    delimiter: Vec<u8>,
    limits: MultipartLimits,
    state: State,
    /// Bytes received and not yet handed back.
    buf: Vec<u8>,
    /// Where unread bytes start in `buf`.
    pos: usize,
    parts: usize,
    /// Data bytes of the current part, and its limit.
    part_bytes: u64,
    part_limit: u64,
    part_is_file: bool,
    skipped: usize,
}

impl Parser {
    pub(crate) fn new(boundary: &str, limits: MultipartLimits) -> Self {
        let mut delimiter = b"\r\n--".to_vec();
        delimiter.extend_from_slice(boundary.as_bytes());
        Self {
            delimiter,
            limits,
            state: State::Preamble,
            buf: b"\r\n".to_vec(),
            pos: 0,
            parts: 0,
            part_bytes: 0,
            part_limit: 0,
            part_is_file: false,
            skipped: 0,
        }
    }

    /// Adds the next piece of the body.
    pub(crate) fn push(&mut self, data: &[u8]) {
        if self.state == State::Epilogue {
            return;
        }
        // Drop what was read, once it is most of the buffer.
        if self.pos > 0 && self.pos * 2 >= self.buf.len() {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        self.buf.extend_from_slice(data);
    }

    fn unread(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    /// The next event, or `Ok(None)` when more of the body is needed. `eof`
    /// says the body has no more pieces: then a form that has not reached
    /// its closing boundary is an error.
    pub(crate) fn next(&mut self, eof: bool) -> Result<Option<Event>, Problem> {
        loop {
            match self.state {
                State::Preamble => {
                    let unread = self.unread();
                    match find(unread, &self.delimiter) {
                        Some(at) => {
                            self.skip(at + self.delimiter.len())?;
                            self.state = State::AfterBoundary;
                        }
                        None => {
                            // Keep what could be the start of the boundary.
                            let keep = self.delimiter.len() - 1;
                            let drop = unread.len().saturating_sub(keep);
                            self.skip(drop)?;
                            return self.need(eof, "before its first boundary");
                        }
                    }
                }
                State::AfterBoundary => {
                    let unread = self.unread();
                    if unread.len() < 2 {
                        return self.need(eof, "right after a boundary");
                    }
                    if &unread[..2] == b"--" {
                        self.state = State::Epilogue;
                        self.buf = Vec::new();
                        self.pos = 0;
                        return Ok(Some(Event::Done));
                    }
                    // Transport padding (spaces and tabs), then CRLF.
                    let pad = unread
                        .iter()
                        .position(|&b| b != b' ' && b != b'\t')
                        .unwrap_or(unread.len());
                    if unread.len() < pad + 2 {
                        if pad > MAX_SKIPPED {
                            return Err(Problem::Malformed(
                                "too much whitespace after a boundary".into(),
                            ));
                        }
                        return self.need(eof, "right after a boundary");
                    }
                    if &unread[pad..pad + 2] != b"\r\n" {
                        return Err(Problem::Malformed(
                            "a boundary is not followed by a line break or `--` (is the \
                             boundary also inside the data?)"
                                .into(),
                        ));
                    }
                    self.skip(pad + 2)?;
                    self.state = State::Headers;
                }
                State::Headers => {
                    let unread = self.unread();
                    // A part with no header fields at all starts with the
                    // empty line; RFC 7578 still wants a name, refused below.
                    let end = if unread.starts_with(b"\r\n") {
                        Some(0)
                    } else {
                        find(unread, b"\r\n\r\n").map(|at| at + 2)
                    };
                    let Some(end) = end else {
                        // The empty line could still end within the next
                        // three bytes: refuse only once it cannot end
                        // within the limit.
                        if unread.len() > self.limits.max_header_bytes.saturating_add(3) {
                            return Err(self.headers_too_large());
                        }
                        return self.need(eof, "in a part's header fields");
                    };
                    if end > self.limits.max_header_bytes {
                        return Err(self.headers_too_large());
                    }
                    if self.parts == self.limits.max_parts {
                        return Err(Problem::TooLarge(format!(
                            "the form has more than {} parts",
                            self.limits.max_parts
                        )));
                    }
                    let head = parse_head(&unread[..end])?;
                    self.pos += end + 2;
                    self.parts += 1;
                    self.part_bytes = 0;
                    self.part_is_file = head.file_name.is_some();
                    self.part_limit = if self.part_is_file {
                        self.limits.max_file_bytes
                    } else {
                        self.limits.max_field_bytes
                    };
                    self.state = State::Data;
                    return Ok(Some(Event::Part(head)));
                }
                State::Data => {
                    let unread = self.unread();
                    let (data_len, ended) = match find(unread, &self.delimiter) {
                        Some(at) => (at, true),
                        // Everything but what could be the start of the
                        // delimiter is data.
                        None => (unread.len().saturating_sub(self.delimiter.len() - 1), false),
                    };
                    if data_len > 0 {
                        let data = unread[..data_len].to_vec();
                        self.part_bytes += data_len as u64;
                        if self.part_bytes > self.part_limit {
                            let what = if self.part_is_file { "file" } else { "field" };
                            return Err(Problem::TooLarge(format!(
                                "a {what} of the form has more than {} bytes",
                                self.part_limit
                            )));
                        }
                        self.pos += data_len;
                        return Ok(Some(Event::Data(data)));
                    }
                    if ended {
                        self.pos += self.delimiter.len();
                        self.state = State::AfterBoundary;
                        return Ok(Some(Event::PartEnd));
                    }
                    return self.need(eof, "in a part's data");
                }
                State::Epilogue => return Ok(None),
            }
        }
    }

    /// Skips bytes of preamble or padding, within [`MAX_SKIPPED`].
    fn skip(&mut self, n: usize) -> Result<(), Problem> {
        self.pos += n;
        if self.state == State::Preamble {
            // The `\r\n` the parser put in front is not the client's.
            self.skipped += n;
            if self.skipped > MAX_SKIPPED + 2 + self.delimiter.len() {
                return Err(Problem::Malformed(format!(
                    "no boundary in the first {MAX_SKIPPED} bytes of the body (does the \
                     boundary in Content-Type match the body's?)"
                )));
            }
        }
        Ok(())
    }

    fn need(&self, eof: bool, where_: &str) -> Result<Option<Event>, Problem> {
        if eof {
            Err(Problem::Malformed(format!(
                "the body ended {where_}, before the form's closing boundary"
            )))
        } else {
            Ok(None)
        }
    }

    fn headers_too_large(&self) -> Problem {
        Problem::TooLarge(format!(
            "a part of the form has more than {} bytes of header fields",
            self.limits.max_header_bytes
        ))
    }

    /// Whether the closing boundary has been read.
    pub(crate) fn is_done(&self) -> bool {
        self.state == State::Epilogue
    }
}

/// Where `needle` first occurs in `hay`. Looks for the needle's first byte
/// eight bytes at a time.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let first = *needle.first()?;
    let mut from = 0;
    while from + needle.len() <= hay.len() {
        let at = from + find_byte(&hay[from..=hay.len() - needle.len()], first)?;
        if &hay[at..at + needle.len()] == needle {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

/// Where `byte` first occurs in `hay`, eight bytes at a time.
fn find_byte(hay: &[u8], byte: u8) -> Option<usize> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let pattern = LO * u64::from(byte);
    let mut chunks = hay.chunks_exact(8);
    let mut base = 0;
    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().expect("8 bytes"));
        let x = word ^ pattern;
        // A zero byte in `x` is a match (the classic "has zero byte").
        if (x.wrapping_sub(LO) & !x & HI) != 0 {
            return chunk.iter().position(|&b| b == byte).map(|i| base + i);
        }
        base += 8;
    }
    chunks
        .remainder()
        .iter()
        .position(|&b| b == byte)
        .map(|i| base + i)
}

/// Parses a part's header block (each field ending in CRLF).
fn parse_head(block: &[u8]) -> Result<PartHead, Problem> {
    let bad = |why: String| Problem::Malformed(why);
    let text = std::str::from_utf8(block)
        .map_err(|_| bad("a part's header fields are not valid UTF-8".into()))?;
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in text.split_terminator("\r\n") {
        if line.starts_with([' ', '\t']) {
            return Err(bad(
                "a part's header field is folded over two lines (obsolete, refused)".into(),
            ));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| bad(format!("a part's header line {:?} has no ':'", Clip(line))))?;
        if name.is_empty() || !crate::header::is_token(name) {
            return Err(bad(format!("{:?} is not a header field name", Clip(name))));
        }
        let value = value.trim_matches([' ', '\t']);
        if value.chars().any(|c| c.is_control() && c != '\t') {
            return Err(bad(format!(
                "the part's {name} header has control characters"
            )));
        }
        if headers.len() == MAX_PART_HEADERS {
            return Err(Problem::TooLarge(format!(
                "a part of the form has more than {MAX_PART_HEADERS} header fields"
            )));
        }
        headers.push((name.to_ascii_lowercase(), value.to_owned()));
    }
    let one = |name: &str| -> Result<Option<&str>, Problem> {
        let mut found = headers.iter().filter(|(n, _)| n == name);
        let first = found.next().map(|(_, v)| v.as_str());
        if found.next().is_some() {
            return Err(Problem::Malformed(format!("a part has two {name} headers")));
        }
        Ok(first)
    };
    let disposition = one("content-disposition")?.ok_or_else(|| {
        bad("a part has no Content-Disposition header (RFC 7578 requires one)".into())
    })?;
    let (name, file_name) = parse_disposition(disposition)?;
    let content_type = one("content-type")?.map(str::to_owned);
    Ok(PartHead {
        name,
        file_name,
        content_type,
        headers,
    })
}

/// `form-data; name="x"; filename="y"`: the name, and the file name with
/// any directory removed.
fn parse_disposition(value: &str) -> Result<(String, Option<String>), Problem> {
    let bad = |why: String| Problem::Malformed(why);
    let mut rest = value;
    let kind = take_token(&mut rest);
    if !kind.eq_ignore_ascii_case("form-data") {
        return Err(bad(format!(
            "a part's Content-Disposition is {:?}, not form-data",
            Clip(kind)
        )));
    }
    let mut name = None;
    let mut file_name = None;
    let mut file_name_star = None;
    loop {
        rest = rest.trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            break;
        }
        rest = rest.strip_prefix(';').ok_or_else(|| {
            bad(format!(
                "a part's Content-Disposition {:?} is malformed",
                Clip(value)
            ))
        })?;
        rest = rest.trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            break;
        }
        let param = take_token(&mut rest).to_ascii_lowercase();
        rest = rest.trim_start_matches([' ', '\t']);
        rest = rest.strip_prefix('=').ok_or_else(|| {
            bad(format!(
                "the {param} parameter of a part's Content-Disposition has no value"
            ))
        })?;
        rest = rest.trim_start_matches([' ', '\t']);
        let v = if rest.starts_with('"') {
            take_quoted(&mut rest).ok_or_else(|| {
                bad(format!(
                    "the {param} parameter of a part's Content-Disposition has an unclosed quote"
                ))
            })?
        } else {
            take_token(&mut rest).to_owned()
        };
        let slot = match param.as_str() {
            "name" => &mut name,
            "filename" => &mut file_name,
            "filename*" => &mut file_name_star,
            _ => continue,
        };
        if slot.replace(v).is_some() {
            return Err(bad(format!(
                "a part's Content-Disposition has two {param} parameters"
            )));
        }
    }
    let name = name.ok_or_else(|| {
        bad("a part's Content-Disposition has no name (RFC 7578 requires one)".into())
    })?;
    // RFC 7578 4.2: filename* should not be sent, but some clients do; it
    // wins when it decodes (RFC 8187: UTF-8''percent-encoded).
    let file_name = file_name_star
        .as_deref()
        .and_then(decode_ext_value)
        .or(file_name)
        .map(|f| base_name(&f));
    Ok((name, file_name))
}

/// The value of a token (up to `;`, `=` or whitespace), taken off `rest`.
fn take_token<'a>(rest: &mut &'a str) -> &'a str {
    let end = rest.find([';', '=', ' ', '\t']).unwrap_or(rest.len());
    let (token, after) = rest.split_at(end);
    *rest = after;
    token
}

/// A quoted string taken off `rest` (which starts with `"`), unescaped.
/// Browsers do not escape: they send `%22` for `"` in a file name and keep
/// backslashes as they are. So a backslash escapes only `"` and `\`.
fn take_quoted(rest: &mut &str) -> Option<String> {
    let body = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = body.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => {
                *rest = &body[i + 1..];
                return Some(out);
            }
            '\\' => match body[i + 1..].chars().next() {
                Some(next @ ('"' | '\\')) => {
                    out.push(next);
                    chars.next();
                }
                _ => out.push('\\'),
            },
            c => out.push(c),
        }
    }
    None
}

/// An RFC 8187 value (`UTF-8''na%C3%AFve.txt`), decoded; `None` for any
/// other charset or a bad escape.
fn decode_ext_value(v: &str) -> Option<String> {
    let mut parts = v.splitn(3, '\'');
    let charset = parts.next()?;
    let _language = parts.next()?;
    let encoded = parts.next()?;
    if !charset.eq_ignore_ascii_case("utf-8") {
        return None;
    }
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut it = encoded.bytes();
    while let Some(b) = it.next() {
        if b == b'%' {
            let hex = |b: Option<u8>| (b? as char).to_digit(16);
            let hi = hex(it.next())?;
            let lo = hex(it.next())?;
            bytes.push((hi * 16 + lo) as u8);
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8(bytes).ok()
}

/// The last component of a file name: what follows the last `/` or `\`.
/// Browsers send the name alone, but some clients send a whole path, and
/// a handler that joins it to a directory must not leave that directory.
/// `.` and `..` become empty.
fn base_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let base = base.trim_matches(char::from(0));
    if base == "." || base == ".." {
        String::new()
    } else {
        base.to_owned()
    }
}

/// Text in an error message, cut to 80 bytes.
struct Clip<'a>(&'a str);

impl fmt::Debug for Clip<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut end = self.0.len().min(80);
        while !self.0.is_char_boundary(end) {
            end -= 1;
        }
        fmt::Debug::fmt(&self.0[..end], f)
    }
}

// ------------------------------------------------------------------ async

/// Where the body comes from.
enum Source<'r> {
    /// Received whole: handed to the parser [`MEMORY_PIECE`] bytes at a
    /// time, so that it never holds a second copy of the body.
    Memory(&'r [u8]),
    /// Read as it arrives.
    Stream(giong_http::BodyStream),
}

/// A `multipart/form-data` body read one part at a time: see
/// [`Req::multipart`](crate::Req::multipart).
pub struct Multipart<'r> {
    source: Source<'r>,
    parser: Parser,
    eof: bool,
    /// The part being read has events left (its data and its end).
    in_part: bool,
}

impl fmt::Debug for Multipart<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Multipart")
            .field("parts", &self.parser.parts)
            .field("done", &self.parser.is_done())
            .finish_non_exhaustive()
    }
}

impl<'r> Multipart<'r> {
    pub(crate) fn new<S>(req: &'r Req<S>, limits: MultipartLimits) -> Result<Self, Error> {
        let content_type = req.header_str("content-type").ok_or_else(|| {
            Error::coded(
                415,
                Code::WebUnsupportedMediaType,
                "the request has no Content-Type; a form upload is multipart/form-data",
            )
        })?;
        let boundary = boundary_of(content_type).map_err(Problem::into_error)?;
        let source = match req.body_stream() {
            Some(stream) => Source::Stream(stream),
            None => Source::Memory(req.body()),
        };
        Ok(Self {
            source,
            parser: Parser::new(&boundary, limits),
            eof: false,
            in_part: false,
        })
    }

    /// The next event, reading more of the body when needed.
    async fn event(&mut self) -> Result<Event, Error> {
        loop {
            if let Some(event) = self.parser.next(self.eof).map_err(Problem::into_error)? {
                return Ok(event);
            }
            match &mut self.source {
                Source::Memory(body) => {
                    if body.is_empty() {
                        self.eof = true;
                    } else {
                        let (piece, rest) = body.split_at(body.len().min(MEMORY_PIECE));
                        self.parser.push(piece);
                        *body = rest;
                    }
                }
                Source::Stream(stream) => match stream.chunk().await? {
                    Some(piece) => self.parser.push(&piece),
                    None => self.eof = true,
                },
            }
        }
    }

    /// The next part of the form, or `Ok(None)` after the last one. The
    /// data of a part not read to its end is skipped.
    ///
    /// Cancel safe only between parts: dropping the future while it reads
    /// the body loses the piece being read, and the form cannot be read on.
    ///
    /// # Errors
    ///
    /// `400` (`GIONG-E1214`) for a body that is not a well-formed form (no
    /// closing boundary, a part without a `Content-Disposition` naming it,
    /// header fields that do not parse); `413` (`GIONG-E1215`) past a
    /// [`MultipartLimits`] limit; the body's own errors on a streaming route
    /// (`GIONG-E1111` past the route's limit, `GIONG-E1112` cut short).
    pub async fn next_field(&mut self) -> Result<Option<Field<'_, 'r>>, Error> {
        // Skip what is left of the part before.
        while self.in_part {
            if let Event::PartEnd = self.event().await? {
                self.in_part = false;
            }
        }
        if self.parser.is_done() {
            return Ok(None);
        }
        match self.event().await? {
            Event::Part(head) => {
                self.in_part = true;
                Ok(Some(Field { form: self, head }))
            }
            Event::Done => Ok(None),
            // The parser gives data and part ends only inside a part.
            Event::Data(_) | Event::PartEnd => unreachable!("data outside a part"),
        }
    }
}

/// One part of a form: a field or a file. Read its data with
/// [`chunk`](Self::chunk), [`bytes`](Self::bytes) or [`text`](Self::text).
pub struct Field<'m, 'r> {
    form: &'m mut Multipart<'r>,
    head: PartHead,
}

impl fmt::Debug for Field<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Field")
            .field("name", &self.head.name)
            .field("file_name", &self.head.file_name)
            .field("content_type", &self.head.content_type)
            .finish_non_exhaustive()
    }
}

impl Field<'_, '_> {
    /// The field's name (`name` in its `Content-Disposition`).
    pub fn name(&self) -> &str {
        &self.head.name
    }

    /// The file's name for an upload, `None` for a plain field. Only the
    /// last component of what the client sent: whatever follows its last
    /// `/` or `\`, and empty for `.` or `..`, so it cannot name another
    /// directory. Still the client's choice: check it before using it as
    /// a path.
    pub fn file_name(&self) -> Option<&str> {
        self.head.file_name.as_deref()
    }

    /// The part's `Content-Type`, as the client sent it.
    pub fn content_type(&self) -> Option<&str> {
        self.head.content_type.as_deref()
    }

    /// Any header field of the part, by name (any case).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The next piece of the part's data, or `Ok(None)` at its end.
    ///
    /// Cancel safety and errors as for
    /// [`Multipart::next_field`](Multipart::next_field).
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, Error> {
        if !self.form.in_part {
            return Ok(None);
        }
        match self.form.event().await? {
            Event::Data(data) => Ok(Some(data)),
            Event::PartEnd => {
                self.form.in_part = false;
                Ok(None)
            }
            Event::Part(_) | Event::Done => unreachable!("a part ends before the next"),
        }
    }

    /// The rest of the part's data, in memory (within
    /// [`MultipartLimits`]).
    ///
    /// Not cancel safe: dropping the future loses the data read so far,
    /// and the form cannot be read on, as with
    /// [`Multipart::next_field`].
    pub async fn bytes(mut self) -> Result<Vec<u8>, Error> {
        let mut all = Vec::new();
        while let Some(piece) = self.chunk().await? {
            if all.is_empty() {
                all = piece;
            } else {
                all.extend_from_slice(&piece);
            }
        }
        Ok(all)
    }

    /// The rest of the part's data as text.
    ///
    /// Not cancel safe, as [`bytes`](Self::bytes).
    ///
    /// # Errors
    ///
    /// As [`bytes`](Self::bytes), and `400` (`GIONG-E1214`) if it is not
    /// UTF-8.
    pub async fn text(self) -> Result<String, Error> {
        let name = self.head.name.clone();
        String::from_utf8(self.bytes().await?).map_err(|_| {
            Error::coded(
                400,
                Code::WebBadMultipart,
                format!("the form field {:?} is not valid UTF-8", Clip(&name)),
            )
        })
    }
}

/// Parses a whole body: every part's head and data. For tests and fuzzing.
#[cfg(any(test, fuzzing))]
pub(crate) fn parse_all(
    boundary: &str,
    pieces: &[&[u8]],
    limits: MultipartLimits,
) -> Result<Vec<(PartHead, Vec<u8>)>, Problem> {
    let mut parser = Parser::new(boundary, limits);
    let mut out: Vec<(PartHead, Vec<u8>)> = Vec::new();
    let mut pieces = pieces.iter();
    let mut eof = false;
    loop {
        match parser.next(eof)? {
            Some(Event::Part(head)) => out.push((head, Vec::new())),
            Some(Event::Data(data)) => out
                .last_mut()
                .expect("data inside a part")
                .1
                .extend_from_slice(&data),
            Some(Event::PartEnd) => {}
            Some(Event::Done) => return Ok(out),
            None => match pieces.next() {
                Some(p) => parser.push(p),
                None => eof = true,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: &str = "----formB0und4ry";

    fn form(parts: &[(&str, Option<&str>, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, file, data) in parts {
            out.extend_from_slice(format!("--{B}\r\n").as_bytes());
            match file {
                Some(f) => out.extend_from_slice(
                    format!(
                        "Content-Disposition: form-data; name=\"{name}\"; filename=\"{f}\"\r\n\
                         Content-Type: application/octet-stream\r\n\r\n"
                    )
                    .as_bytes(),
                ),
                None => out.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
                ),
            }
            out.extend_from_slice(data);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(format!("--{B}--\r\n").as_bytes());
        out
    }

    fn parse(body: &[u8]) -> Result<Vec<(PartHead, Vec<u8>)>, Problem> {
        parse_all(B, &[body], MultipartLimits::new())
    }

    #[test]
    fn boundaries_are_read_from_the_content_type() {
        assert_eq!(
            boundary_of("multipart/form-data; boundary=abc").unwrap(),
            "abc"
        );
        assert_eq!(
            boundary_of("Multipart/Form-Data;charset=utf-8; BOUNDARY=\"a b:c\"").unwrap(),
            "a b:c"
        );
        for bad in [
            "multipart/form-data",
            "multipart/form-data; boundary=",
            "multipart/form-data; boundary=\"abc",
            "multipart/form-data; boundary=a; boundary=b",
            "multipart/form-data; boundary=\"ab c \"",
            "multipart/mixed; boundary=abc",
            "application/json",
        ] {
            assert!(boundary_of(bad).is_err(), "{bad}");
        }
        let long = format!("multipart/form-data; boundary={}", "a".repeat(71));
        assert!(boundary_of(&long).is_err());
    }

    #[test]
    fn fields_and_files_come_out_as_sent() {
        let body = form(&[
            ("title", None, b"hello"),
            (
                "doc",
                Some("report.pdf"),
                b"%PDF\r\n--not-the-boundary\r\n\x00\xff",
            ),
            ("empty", None, b""),
        ]);
        let parts = parse(&body).unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].0.name, "title");
        assert_eq!(parts[0].0.file_name, None);
        assert_eq!(parts[0].1, b"hello");
        assert_eq!(parts[1].0.file_name.as_deref(), Some("report.pdf"));
        assert_eq!(
            parts[1].0.content_type.as_deref(),
            Some("application/octet-stream")
        );
        assert_eq!(parts[1].1, b"%PDF\r\n--not-the-boundary\r\n\x00\xff");
        assert_eq!(parts[2].1, b"");
    }

    #[test]
    fn any_split_of_the_body_gives_the_same_parts() {
        let data: Vec<u8> = (0..3000u32).map(|i| (i * 7 % 251) as u8).collect();
        let body = form(&[
            ("a", None, b"x\r\n-"),
            ("f", Some("f.bin"), &data),
            ("b", None, format!("\r\n--{}", &B[..B.len() - 1]).as_bytes()),
        ]);
        let whole = parse(&body).unwrap();
        assert_eq!(whole[1].1, data);
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..300 {
            let mut pieces = Vec::new();
            let mut at = 0;
            while at < body.len() {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let n = 1 + (seed % 64) as usize;
                let end = (at + n).min(body.len());
                pieces.push(&body[at..end]);
                at = end;
            }
            assert_eq!(
                parse_all(B, &pieces, MultipartLimits::new()).unwrap(),
                whole
            );
        }
        // One byte at a time.
        let bytes: Vec<&[u8]> = body.chunks(1).collect();
        assert_eq!(parse_all(B, &bytes, MultipartLimits::new()).unwrap(), whole);
    }

    #[test]
    fn preamble_padding_and_epilogue_are_skipped() {
        let body = format!(
            "preamble text\r\n--{B} \t\r\nContent-Disposition: form-data; name=a\r\n\r\n1\r\n\
             --{B}--  trailing epilogue"
        );
        let parts = parse(body.as_bytes()).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].0.name, "a");
        assert_eq!(parts[0].1, b"1");
    }

    #[test]
    fn file_names_lose_their_directories() {
        for (sent, kept) in [
            ("../../etc/passwd", "passwd"),
            ("C:\\Users\\a\\photo.jpg", "photo.jpg"),
            ("..", ""),
            ("dir/", ""),
            ("plain.txt", "plain.txt"),
        ] {
            let body = format!(
                "--{B}\r\nContent-Disposition: form-data; name=\"f\"; filename=\"{sent}\"\r\n\r\n\
                 x\r\n--{B}--"
            );
            let parts = parse(body.as_bytes()).unwrap();
            assert_eq!(parts[0].0.file_name.as_deref(), Some(kept), "{sent}");
        }
        let body = format!(
            "--{B}\r\nContent-Disposition: form-data; name=\"f\"; filename=\"fallback.txt\"; \
             filename*=UTF-8''na%C3%AFve%2F..%2Fx.txt\r\n\r\nx\r\n--{B}--"
        );
        let parts = parse(body.as_bytes()).unwrap();
        assert_eq!(parts[0].0.file_name.as_deref(), Some("x.txt"));
    }

    #[test]
    fn quoted_values_keep_backslashes_browsers_send() {
        let body = format!(
            "--{B}\r\nContent-Disposition: form-data; name=\"a\\\"b\"; filename=\"x\\y.txt\"\r\n\
             \r\nv\r\n--{B}--"
        );
        let parts = parse(body.as_bytes()).unwrap();
        assert_eq!(parts[0].0.name, "a\"b");
        // `\y` is not an escape: kept, then the directory part removed.
        assert_eq!(parts[0].0.file_name.as_deref(), Some("y.txt"));
    }

    #[test]
    fn malformed_forms_are_refused() {
        let cases: Vec<String> = vec![
            // No closing boundary.
            format!("--{B}\r\nContent-Disposition: form-data; name=a\r\n\r\nx"),
            format!("--{B}\r\nContent-Disposition: form-data; name=a\r\n\r\nx\r\n--{B}"),
            // No boundary at all.
            "just text".into(),
            String::new(),
            // A part without Content-Disposition, or without a name.
            format!("--{B}\r\nContent-Type: text/plain\r\n\r\nx\r\n--{B}--"),
            format!("--{B}\r\nContent-Disposition: form-data\r\n\r\nx\r\n--{B}--"),
            format!("--{B}\r\nContent-Disposition: attachment; name=a\r\n\r\nx\r\n--{B}--"),
            // Two names, two dispositions.
            format!("--{B}\r\nContent-Disposition: form-data; name=a; name=b\r\n\r\nx\r\n--{B}--"),
            format!(
                "--{B}\r\nContent-Disposition: form-data; name=a\r\nContent-Disposition: \
                 form-data; name=b\r\n\r\nx\r\n--{B}--"
            ),
            // Folded or broken header lines.
            format!("--{B}\r\nContent-Disposition: form-data;\r\n name=a\r\n\r\nx\r\n--{B}--"),
            format!("--{B}\r\nno colon here\r\n\r\nx\r\n--{B}--"),
            // A boundary followed by something else.
            format!("--{B}X\r\nContent-Disposition: form-data; name=a\r\n\r\nx\r\n--{B}--"),
            // An unclosed quote.
            format!("--{B}\r\nContent-Disposition: form-data; name=\"a\r\n\r\nx\r\n--{B}--"),
        ];
        for body in cases {
            assert!(
                matches!(parse(body.as_bytes()), Err(Problem::Malformed(_))),
                "{body:?} gave {:?}",
                parse(body.as_bytes())
            );
        }
    }

    #[test]
    fn limits_are_kept() {
        let big = vec![b'a'; 2000];
        let body = form(&[("a", None, &big)]);
        let limits = MultipartLimits::new().max_field_bytes(1999);
        assert!(matches!(
            parse_all(B, &[&body], limits),
            Err(Problem::TooLarge(_))
        ));
        assert!(parse_all(B, &[&body], MultipartLimits::new().max_field_bytes(2000)).is_ok());

        let body = form(&[("f", Some("x"), &big)]);
        let limits = MultipartLimits::new()
            .max_file_bytes(100)
            .max_field_bytes(1);
        assert!(matches!(
            parse_all(B, &[&body], limits),
            Err(Problem::TooLarge(_))
        ));

        let body = form(&[("a", None, b"1"), ("b", None, b"2"), ("c", None, b"3")]);
        assert!(matches!(
            parse_all(B, &[&body], MultipartLimits::new().max_parts(2)),
            Err(Problem::TooLarge(_))
        ));
        assert_eq!(
            parse_all(B, &[&body], MultipartLimits::new().max_parts(3))
                .unwrap()
                .len(),
            3
        );

        let long_header = format!(
            "--{B}\r\nContent-Disposition: form-data; name=a\r\nX-Pad: {}\r\n\r\nx\r\n--{B}--",
            "p".repeat(200)
        );
        assert!(matches!(
            parse_all(
                B,
                &[long_header.as_bytes()],
                MultipartLimits::new().max_header_bytes(100)
            ),
            Err(Problem::TooLarge(_))
        ));
        // A header block that never ends is refused once past the limit,
        // without waiting for the rest of the body.
        let mut parser = Parser::new(B, MultipartLimits::new().max_header_bytes(100));
        parser.push(format!("--{B}\r\n").as_bytes());
        parser.push(&[b'x'; 200]);
        assert!(matches!(parser.next(false), Err(Problem::TooLarge(_))));

        // A preamble without a boundary is refused after 8 KiB.
        let mut parser = Parser::new(B, MultipartLimits::new());
        let mut refused = false;
        for _ in 0..100 {
            parser.push(&[b'x'; 1024]);
            if parser.next(false).is_err() {
                refused = true;
                break;
            }
        }
        assert!(refused);
    }

    #[test]
    fn the_search_finds_every_occurrence_position() {
        let hay: Vec<u8> = (0..200u8).collect();
        for at in 0..195 {
            assert_eq!(find(&hay, &hay[at..at + 5]), Some(at));
        }
        assert_eq!(find(b"aaab", b"aab"), Some(1));
        assert_eq!(find(b"abc", b"abcd"), None);
        assert_eq!(find(b"", b"a"), None);
        for byte in 0..=255u8 {
            let mut hay = vec![byte.wrapping_add(1); 37];
            for at in 0..37 {
                hay[at] = byte;
                assert_eq!(find_byte(&hay, byte), Some(at.min(at)));
                hay[at] = byte.wrapping_add(1);
            }
            assert_eq!(find_byte(&hay, byte), None);
        }
    }
}
