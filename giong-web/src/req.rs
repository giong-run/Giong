//! The request a handler gets: giong-http's request, plus what routing found.

use std::any::Any;
use std::borrow::Cow;
use std::fmt;
use std::net::SocketAddr;
use std::rc::Rc;
use std::str::FromStr;

use giong::error::Code;
use giong_http::Request;

use crate::percent;
use crate::route::Params;
use crate::Error;

/// What a route knows about itself: its pattern and parameter names.
#[derive(Debug)]
pub(crate) struct RouteInfo {
    pub(crate) pattern: Box<str>,
    pub(crate) names: Box<[Box<str>]>,
    /// The last name is a catch-all, whose value may span segments.
    pub(crate) catch_all: bool,
}

/// Longest request id kept.
pub(crate) const MAX_ID: usize = 64;

/// A request id, stored inline so that copying it costs nothing.
#[derive(Clone, Copy)]
pub(crate) struct IdBuf {
    len: u8,
    bytes: [u8; MAX_ID],
}

impl IdBuf {
    /// `None` unless `id` is 1 to 64 characters from `A-Z a-z 0-9 - _ . : /
    /// + =`.
    pub(crate) fn new(id: &str) -> Option<IdBuf> {
        let ok = !id.is_empty()
            && id.len() <= MAX_ID
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:/+=".contains(&b));
        ok.then(|| {
            let mut bytes = [0; MAX_ID];
            bytes[..id.len()].copy_from_slice(id.as_bytes());
            IdBuf {
                len: id.len() as u8,
                bytes,
            }
        })
    }

    pub(crate) fn as_str(&self) -> &str {
        // Only ASCII is ever stored.
        std::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("")
    }
}

/// An HTTP request, as a giong-web handler sees it.
///
/// It holds giong-http's [`Request`] (method, path, headers, body), the
/// router's state `S`, the route that matched and its path parameters.
///
/// ```
/// use giong_web::{Error, Req, Response};
///
/// struct App {
///     greeting: String,
/// }
///
/// // GET /hello/{name}?times=3
/// async fn hello(req: Req<App>) -> Result<Response, Error> {
///     let name: String = req.param("name")?;
///     let times = req.query_param::<usize>("times")?.unwrap_or(1);
///     let line = format!("{}, {name}!\n", req.state().greeting);
///     Ok(Response::text(line.repeat(times.min(10))))
/// }
/// ```
pub struct Req<S = ()> {
    http: Request,
    state: Rc<S>,
    route: Option<Rc<RouteInfo>>,
    params: Params,
    id: Option<IdBuf>,
    extensions: Vec<Box<dyn Any>>,
    /// The longest body the `Compression` middleware would compress for this
    /// request, 0 without it: what `files` reads instead of sending from the
    /// page cache.
    pub(crate) gzip_up_to: usize,
}

impl<S> Req<S> {
    pub(crate) fn new(
        http: Request,
        state: Rc<S>,
        route: Option<Rc<RouteInfo>>,
        params: Params,
    ) -> Self {
        Self {
            http,
            state,
            route,
            params,
            id: None,
            extensions: Vec::new(),
            gzip_up_to: 0,
        }
    }

    /// The state given to [`Router::build`](crate::Router::build).
    pub fn state(&self) -> &S {
        &self.state
    }

    /// The state, shared: for a task spawned from the handler, which
    /// cannot borrow from the request.
    pub fn state_rc(&self) -> Rc<S> {
        self.state.clone()
    }

    /// The path parameter `name`, percent-decoded and parsed as `T`.
    ///
    /// For the route `/users/{id}` and the path `/users/42`,
    /// `req.param::<u64>("id")` is `Ok(42)`. `T` is any [`FromStr`] type:
    /// `String`, the integers, `bool`, `Uuid` from the `uuid` crate...
    ///
    /// # Values that could leave a directory
    ///
    /// The value is refused, with a `400`, when once decoded it could name
    /// a file outside the directory a handler joins it to, or end a C
    /// string early:
    ///
    /// * a `.` or `..` segment, whether sent as is (`/files/../x`, which
    ///   giong-http passes on unchanged) or encoded (`%2E%2E`, `..%2F`);
    /// * a NUL character (`%00`);
    /// * a `/` (`%2F`) in a one-segment parameter (`{name}`), which would
    ///   make it several segments;
    /// * a catch-all (`{*path}`) value that starts with `/` (`/files//etc`),
    ///   which `Path::join` would take as an absolute path;
    /// * on Windows, also: a `\` (`%5C`), which separates directories there
    ///   as `/` does (so `..\` is refused, a one-segment parameter holds no
    ///   `\`, and a value starting with `\` or `\\server` is refused); a `:`
    ///   (`C:\`, `C:x`, a file's `:stream`); a segment that is `.` or `..`
    ///   once Windows drops the spaces at its end; a name that ends in `.`
    ///   or a space, which Windows drops, opening another file (`.env.` is
    ///   `.env`); a name with `~` and a digit before its extension, which
    ///   Windows may read as the short 8.3 name of another file
    ///   (`SECRE~1.TXT` for `secret-keys.txt`); and the name of a device
    ///   (`CON`, `NUL`, `COM0`, `COM¹`, `nul.txt`...), which Windows opens
    ///   instead of a file. A value such
    ///   as a time (`10:00`) or a URN is therefore refused on Windows: read
    ///   it with [`param_raw`](Self::param_raw) and parse it yourself.
    ///
    /// So a catch-all can be joined to a directory as it is:
    ///
    /// ```
    /// use std::path::Path;
    /// use giong_web::{Error, Req, Response};
    ///
    /// // GET /files/{*path}
    /// async fn file(req: Req) -> Result<Response, Error> {
    ///     // Never `..`, `.`, NUL or absolute: it stays under /srv/files
    ///     // (unless a symbolic link in there leads out).
    ///     let path: String = req.param("path")?;
    ///     let full = Path::new("/srv/files").join(&path);
    ///     # let _ = full;
    ///     # Ok(Response::new(204))
    /// }
    /// ```
    ///
    /// A route that wants such values reads [`param_raw`](Self::param_raw)
    /// instead and decodes and checks them itself.
    ///
    /// # Errors
    ///
    /// * `400` (`GIONG-E1205`) when the value is not a valid `T`, is not
    ///   valid percent-encoded UTF-8, or is one of the values above. The
    ///   detail names the parameter.
    /// * `500` (`GIONG-E1206`) when the route has no parameter `name`: a bug
    ///   in the handler, such as a misspelt name.
    pub fn param<T>(&self, name: &str) -> Result<T, Error>
    where
        T: FromStr,
        T::Err: fmt::Display,
    {
        let (raw, catch_all) = self.raw_param(name)?;
        let bad = |why: &str| {
            Error::coded(
                400,
                Code::WebBadParameter,
                format!("path parameter `{name}`: {why}"),
            )
        };
        let text = percent::decode(raw).map_err(|e| bad(e.describe()))?;
        check_path_value(&text, catch_all).map_err(bad)?;
        parse_value(&text).map_err(|why| {
            Error::coded(
                400,
                Code::WebBadParameter,
                format!(
                    "path parameter `{name}`: {why}; expected {}",
                    friendly_type::<T>()
                ),
            )
        })
    }

    /// The path parameter `name` exactly as it appears in the path: still
    /// percent-encoded, and without the checks of [`param`](Self::param),
    /// so it may decode to `..`, a NUL, or a `/` in a one-segment parameter.
    ///
    /// For the rare route that wants such values, such as one that passes
    /// a key on to a store where `/` and `..` mean nothing special. Decode
    /// it with a percent-decoding crate, and never join it to a path.
    ///
    /// # Errors
    ///
    /// `500` (`GIONG-E1206`) when the route has no parameter `name`, as for
    /// [`param`](Self::param).
    pub fn param_raw(&self, name: &str) -> Result<&str, Error> {
        self.raw_param(name).map(|(raw, _)| raw)
    }

    /// The path parameter `name` as it appears in the path, and whether it
    /// is a catch-all.
    fn raw_param(&self, name: &str) -> Result<(&str, bool), Error> {
        let route = self.route.as_deref();
        let index = route.and_then(|r| r.names.iter().position(|n| &**n == name));
        let span = index.and_then(|i| self.params.get(i));
        match (span, route, index) {
            (Some((start, end)), Some(r), Some(i)) => {
                let catch_all = r.catch_all && i + 1 == r.names.len();
                let source = if self.params.in_target() {
                    self.http.target()
                } else {
                    self.http.path()
                };
                Ok((&source[start..end], catch_all))
            }
            _ => {
                let pattern = route.map_or("(no route)", |r| &r.pattern);
                Err(Error::coded(
                    500,
                    Code::WebNoSuchParameter,
                    "the server's route has a bug; the server's log says which",
                )
                .with_source(format!(
                    "the route {pattern} has no parameter `{name}`; use one of the names in \
                     braces in the pattern"
                )))
            }
        }
    }

    /// The query-string parameter `name`, percent-decoded (`+` is a space)
    /// and parsed as `T`; `None` when the query string does not have it.
    ///
    /// ```
    /// # use giong_web::{Error, Req, Response};
    /// // GET /users?page=2
    /// async fn list(req: Req) -> Result<Response, Error> {
    ///     let page: u32 = req.query_param("page")?.unwrap_or(1);
    ///     # let _ = page;
    ///     # Ok(Response::new(204))
    /// }
    /// ```
    ///
    /// This and `Req::query` (feature `serde`) follow one strict rule, so
    /// that a middleware and a handler reading the same query string never
    /// see different values: the whole query string must be valid
    /// percent-encoded UTF-8, and the key asked for must appear at most
    /// once. Other keys may repeat.
    ///
    /// # Errors
    ///
    /// `400` (`GIONG-E1205`) when the value is not a valid `T`, the key
    /// appears more than once, or the query string is not valid
    /// percent-encoded UTF-8 anywhere.
    pub fn query_param<T>(&self, name: &str) -> Result<Option<T>, Error>
    where
        T: FromStr,
        T::Err: fmt::Display,
    {
        let bad = |why: String| Error::coded(400, Code::WebBadParameter, why);
        let decode = |s| {
            percent::decode_query(s)
                .map_err(|e| bad(format!("query string: {:?}: {}", Shown(s), e.describe())))
        };
        let mut found = None;
        for (key, value) in percent::query_pairs(self.http.query().unwrap_or("")) {
            let (key, value) = (decode(key)?, decode(value)?);
            if key != name {
                continue;
            }
            if found.is_some() {
                return Err(bad(format!(
                    "query parameter `{name}` appears more than once; send one value per key"
                )));
            }
            found = Some(value);
        }
        let Some(value) = found else {
            return Ok(None);
        };
        parse_value(&value).map(Some).map_err(|why| {
            bad(format!(
                "query parameter `{name}`: {why}; expected {}",
                friendly_type::<T>()
            ))
        })
    }

    /// The pattern of the route that matched, such as `/users/{id}`. `None`
    /// when no route matched (the request is being answered with `404` or
    /// `405`).
    pub fn route(&self) -> Option<&str> {
        self.route.as_deref().map(|r| &*r.pattern)
    }

    /// The name of the matched route's last path parameter.
    pub(crate) fn last_param(&self) -> Option<&str> {
        let names = &self.route.as_deref()?.names;
        names.last().map(|name| &**name)
    }

    /// The matched route itself, shared: for middleware that keep the
    /// pattern past the request.
    pub(crate) fn route_info(&self) -> Option<Rc<RouteInfo>> {
        self.route.clone()
    }

    /// The request id, once the [`RequestId`](crate::middleware::RequestId)
    /// middleware or [`set_request_id`](Self::set_request_id) has set one.
    pub fn request_id(&self) -> Option<&str> {
        self.id.as_ref().map(IdBuf::as_str)
    }

    pub(crate) fn id_buf(&self) -> Option<IdBuf> {
        self.id
    }

    pub(crate) fn set_id_buf(&mut self, id: IdBuf) {
        self.id = Some(id);
    }

    /// Sets the request id, which error responses and the
    /// [`Logger`](crate::middleware::Logger) show.
    ///
    /// Returns `false`, and keeps the old id, unless `id` is 1 to 64
    /// characters from `A-Z`, `a-z`, `0-9` and `-_.:/+=`: an id taken from
    /// a client's header is checked before it reaches a log.
    pub fn set_request_id(&mut self, id: &str) -> bool {
        match IdBuf::new(id) {
            Some(id) => {
                self.id = Some(id);
                true
            }
            None => false,
        }
    }

    /// Attaches `value` for the code further in (a middleware passing the
    /// signed-in user to handlers, say), replacing a value of the same type.
    pub fn set_extension<T: 'static>(&mut self, value: T) {
        match self.extensions.iter_mut().find(|v| v.is::<T>()) {
            Some(slot) => *slot = Box::new(value),
            None => self.extensions.push(Box::new(value)),
        }
    }

    /// The value of type `T` attached with
    /// [`set_extension`](Self::set_extension).
    pub fn extension<T: 'static>(&self) -> Option<&T> {
        self.extensions.iter().find_map(|v| v.downcast_ref())
    }

    /// The request method, such as `GET`.
    pub fn method(&self) -> &str {
        self.http.method()
    }

    /// The path, without the query string, still percent-encoded.
    pub fn path(&self) -> &str {
        self.http.path()
    }

    /// The query string without the `?`, still encoded.
    pub fn query_string(&self) -> Option<&str> {
        self.http.query()
    }

    /// The first value of the header `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&[u8]> {
        self.http.header(name)
    }

    /// Like [`header`](Self::header), for values that are valid UTF-8.
    pub fn header_str(&self, name: &str) -> Option<&str> {
        self.http.header_str(name)
    }

    /// The value of the cookie `name` (case-sensitive), as the client sent
    /// it: see [`Request::cookie`](giong_http::Request::cookie). Set one with
    /// [`Response::cookie`](crate::Response::cookie).
    ///
    /// ```
    /// use giong_web::{Error, Req, Response};
    ///
    /// async fn me(req: Req) -> Result<Response, Error> {
    ///     let Some(session) = req.cookie("session") else {
    ///         return Ok(Response::redirect(303, "/login"));
    ///     };
    ///     // Look the session up: the client can send any value.
    ///     # let _ = session;
    ///     # Ok(Response::new(204))
    /// }
    /// ```
    pub fn cookie(&self, name: &str) -> Option<&str> {
        self.http.cookie(name)
    }

    /// The request body, received in full before the handler runs (within
    /// the server's `max_body_size`). Empty on a route that reads its body
    /// as a stream: see [`body_stream`](Self::body_stream).
    pub fn body(&self) -> &[u8] {
        self.http.body()
    }

    /// The request body as it arrives, on a route of a router with
    /// [`Router::stream_bodies`](crate::Router::stream_bodies); `None` on
    /// other routes, whose body is in [`body`](Self::body). See
    /// [`BodyStream`](crate::BodyStream).
    pub fn body_stream(&self) -> Option<giong_http::BodyStream> {
        self.http.body_stream()
    }

    /// The body as a `multipart/form-data` form (file uploads, HTML forms
    /// with files), read one part at a time with the default
    /// [`MultipartLimits`](crate::multipart::MultipartLimits): see
    /// [`multipart`](crate::multipart).
    ///
    /// # Errors
    ///
    /// `415` (`GIONG-E1208`) when the request is not `multipart/form-data`;
    /// `400` (`GIONG-E1214`) when its `boundary` is missing or invalid.
    pub fn multipart(&self) -> Result<crate::multipart::Multipart<'_>, Error> {
        self.multipart_with(crate::multipart::MultipartLimits::new())
    }

    /// As [`multipart`](Self::multipart), with other limits.
    pub fn multipart_with(
        &self,
        limits: crate::multipart::MultipartLimits,
    ) -> Result<crate::multipart::Multipart<'_>, Error> {
        crate::multipart::Multipart::new(self, limits)
    }

    /// The claims of the request's bearer token, which the
    /// [`Jwt`](crate::middleware::Jwt) middleware verified, read as JSON
    /// into `T` (feature `jwt`).
    ///
    /// ```
    /// use giong_web::{Error, Req, Response};
    ///
    /// #[derive(serde::Deserialize)]
    /// struct Claims {
    ///     sub: String,
    ///     #[serde(default)]
    ///     admin: bool,
    /// }
    ///
    /// async fn delete_user(req: Req) -> Result<Response, Error> {
    ///     let claims: Claims = req.claims()?;
    ///     if !claims.admin {
    ///         return Err(Error::forbidden("not_admin", format!("{} is not an admin", claims.sub)));
    ///     }
    ///     Ok(Response::new(204))
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// `401` (`GIONG-E1217`) when no token was verified (no `Jwt` on the
    /// route, or [`Jwt::optional`](crate::middleware::Jwt::optional) and
    /// no token sent), or when the claims do not fit `T` (a claim `T`
    /// needs is missing or of another type).
    #[cfg(feature = "jwt")]
    pub fn claims<T: serde::de::DeserializeOwned>(&self) -> Result<T, Error> {
        let Some(crate::jwt::Claims(verified)) = self.extension::<crate::jwt::Claims>() else {
            return Err(Error::coded(
                401,
                giong::error::Code::WebUnauthorized,
                "this request has no verified bearer token",
            )
            .with_header("WWW-Authenticate", "Bearer"));
        };
        giong_json::serde::from_slice(&verified.claims).map_err(|e| {
            Error::coded(
                401,
                giong::error::Code::WebUnauthorized,
                format!("the bearer token's claims do not fit: {e}"),
            )
            .with_header("WWW-Authenticate", "Bearer error=\"invalid_token\"")
        })
    }

    /// The `sub` claim of the request's verified bearer token: who the
    /// token is for (feature `jwt`). `None` when no token was verified or
    /// it has no `sub`.
    #[cfg(feature = "jwt")]
    pub fn subject(&self) -> Option<&str> {
        self.extension::<crate::jwt::Claims>()?.0.sub.as_deref()
    }

    /// The request's trace context, once the
    /// [`Otlp`](crate::middleware::Otlp) middleware ran: the trace and span
    /// ids, and the `traceparent` to send on calls to other services
    /// (feature `otlp`).
    #[cfg(feature = "otlp")]
    pub fn trace(&self) -> Option<&crate::otlp::TraceContext> {
        self.extension::<crate::otlp::TraceContext>()
    }

    /// The client's address; `None` over a Unix socket.
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.http.peer_addr()
    }

    /// giong-http's request, for everything else: every header, the target
    /// as sent, the HTTP version.
    pub fn http(&self) -> &Request {
        &self.http
    }

    /// giong-http's request, taken out.
    pub fn into_http(self) -> Request {
        self.http
    }
}

/// Why a percent-decoded path parameter is refused, if it is: a value that
/// a handler joining it to a directory would take outside that directory.
/// See [`Req::param`].
pub(crate) fn check_path_value(text: &str, catch_all: bool) -> Result<(), &'static str> {
    check_path_value_on(text, catch_all, cfg!(windows))
}

/// [`check_path_value`] for Windows paths or Unix ones, whichever this
/// build joins values to; tested both ways on every platform.
fn check_path_value_on(text: &str, catch_all: bool, windows: bool) -> Result<(), &'static str> {
    // Most values have none of these: one scan, and done. On Windows, a
    // value without them may still name a device (`con`, `nul`...).
    let marked = text.bytes().any(|b| {
        matches!(b, b'.' | b'/' | 0) || (windows && matches!(b, b'\\' | b':' | b' ' | b'~'))
    });
    if !marked && !(windows && names_a_device(text)) {
        return Ok(());
    }
    if text.contains('\0') {
        return Err("a NUL character (%00) is not allowed");
    }
    if windows && text.contains(':') {
        return Err(
            "a `:` (%3A) is not allowed: on Windows it names a drive (`C:`) or a file's stream",
        );
    }
    // On Windows `\` separates directories as `/` does.
    let separator = |c: char| c == '/' || (windows && c == '\\');
    if !catch_all && text.contains(separator) {
        return Err(if windows {
            "a `/` or `\\` (%2F, %5C) is not allowed in a parameter of one segment"
        } else {
            "a `/` (%2F) is not allowed in a parameter of one segment"
        });
    }
    if text.starts_with(separator) {
        return Err(if windows {
            "the value starts with `/` or `\\`, which would make it an absolute or UNC path"
        } else {
            "the value starts with `/`, which would make it an absolute path"
        });
    }
    for written in text.split(separator) {
        // Windows drops the spaces at the end of a name: `.. ` is `..`.
        let segment = if windows {
            written.trim_end_matches(' ')
        } else {
            written
        };
        match segment {
            "." => return Err("a `.` segment is not allowed"),
            ".." => return Err("a `..` segment is not allowed"),
            _ if windows && names_a_device(segment) => {
                return Err(
                    "the name of a Windows device (CON, PRN, AUX, NUL, COM0-9, LPT0-9) is not \
                     allowed",
                )
            }
            _ if windows && looks_short(segment) => {
                return Err(
                    "a name with `~` and a digit before its extension is not allowed: Windows \
                     may read it as the short 8.3 name (`SECRE~1.TXT`) of another file",
                )
            }
            // Windows drops the dots and spaces at the end of a name, so
            // `secret.txt ` opens `secret.txt` and `a/...` opens `a`.
            _ if windows && written.ends_with(['.', ' ']) => {
                return Err(
                    "a name that ends in `.` or a space is not allowed: Windows drops them and \
                     opens another file",
                )
            }
            _ => {}
        }
    }
    Ok(())
}

/// Whether Windows opens `name` (one segment) as a device rather than a
/// file: `CON`, `PRN`, `AUX`, `NUL`, `COM0` to `COM9`, `LPT0` to `LPT9`
/// (and with the superscript digits `¹`, `²`, `³`), `CONIN$` and
/// `CONOUT$`, in any case, with any extension (`nul.txt`) and spaces at the
/// end.
fn names_a_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ');
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .iter()
        .any(|d| stem.eq_ignore_ascii_case(d))
    {
        return true;
    }
    let Some((prefix, rest)) = stem.split_at_checked(3) else {
        return false;
    };
    let mut digit = rest.chars();
    (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
        && matches!(
            (digit.next(), digit.next()),
            (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
        )
}

/// Whether Windows may take `name` (one segment) for the short 8.3 name of
/// another file (`PROGRA~1`, `SECRE~1.TXT`): a `~` followed by a digit
/// before the extension. Such a name opens the long-named file it stands
/// for, so a check of the long name (a deny-list, a prefix) does not see it.
fn looks_short(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("");
    stem.as_bytes()
        .windows(2)
        .any(|w| w[0] == b'~' && w[1].is_ascii_digit())
}

/// Parses a parameter value, with the parser's own words for the failure.
fn parse_value<T>(text: &str) -> Result<T, String>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    text.parse::<T>()
        .map_err(|e| format!("cannot read {:?} ({e})", Shown(text)))
}

/// A value from the client, cut short in error details.
struct Shown<'a>(&'a str);

impl fmt::Debug for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const MAX: usize = 64;
        if self.0.len() <= MAX {
            return fmt::Debug::fmt(self.0, f);
        }
        let mut end = MAX;
        while !self.0.is_char_boundary(end) {
            end -= 1;
        }
        write!(f, "{:?}...", &self.0[..end])
    }
}

/// `an unsigned integer` for `u64`, and so on: what the client should send.
fn friendly_type<T>() -> Cow<'static, str> {
    let name = std::any::type_name::<T>();
    Cow::Borrowed(match name {
        "u8" | "u16" | "u32" | "u64" | "u128" | "usize" => "an unsigned integer",
        "i8" | "i16" | "i32" | "i64" | "i128" | "isize" => "an integer",
        "f32" | "f64" => "a number",
        "bool" => "`true` or `false`",
        "char" => "one character",
        "alloc::string::String" => "text",
        other => return Cow::Owned(format!("a value of type `{other}`")),
    })
}

impl<S> fmt::Debug for Req<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Req")
            .field("method", &self.method())
            .field("target", &self.http.target())
            .field("route", &self.route())
            .field("request_id", &self.request_id())
            .field("body_len", &self.body().len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::check_path_value_on;

    /// What Windows' `Path::join` and file APIs read as a way out of the
    /// directory: `\` separators, drives, UNC and device paths, streams,
    /// and the names of devices.
    #[test]
    fn windows_separators_drives_and_devices_are_refused_there() {
        for (value, catch_all, why) in [
            ("..\\..\\windows\\win.ini", true, "`..`"),
            ("a\\..\\..\\secret", true, "`..`"),
            ("a/..\\x", true, "`..`"),
            (".\\x", true, "`.`"),
            ("a\\.. \\x", true, "`..`"),
            ("a/. /x", true, "`.`"),
            ("\\windows\\win.ini", true, "starts with"),
            ("\\\\server\\share\\x", true, "starts with"),
            ("C:\\windows\\win.ini", true, "`:`"),
            ("C:secret", true, "`:`"),
            ("a/file.txt:stream", true, "`:`"),
            ("a\\b", false, "`\\`"),
            ("..\\secret", false, "`\\`"),
            ("con", false, "device"),
            ("a/NUL.txt", true, "device"),
            ("a/com1", true, "device"),
            ("Lpt9.log", false, "device"),
            ("conout$", false, "device"),
            ("aux ", false, "device"),
            // Superscript digits name devices too.
            ("COM\u{b9}", false, "device"),
            ("lpt\u{b2}.txt", false, "device"),
            ("a/COM\u{b3}", true, "device"),
            // So do COM0 and LPT0.
            ("com0", false, "device"),
            ("a/LPT0.txt", true, "device"),
            // A short 8.3 name opens the file whose long name it stands for,
            // past any check of the long name.
            ("SECRE~1.TXT", false, "8.3"),
            ("a/PROGRA~1/x", true, "8.3"),
            ("env~12", false, "8.3"),
            // Windows drops a name's trailing dots and spaces, so these open
            // another file (`a/.env`, `secret.txt`) or the directory itself.
            ("a/.env.", true, "ends in"),
            ("secret.txt ", false, "ends in"),
            ("secret ", false, "ends in"),
            ("a./b", true, "ends in"),
            ("...", false, "ends in"),
            ("a/...", true, "ends in"),
            ("a/.../b", true, "ends in"),
        ] {
            let e = check_path_value_on(value, catch_all, true)
                .expect_err(&format!("{value:?} must be refused on Windows"));
            assert!(e.contains(why), "{value:?}: {e}");
        }
        for value in [
            "a/b.txt",
            ".env",
            "a/.hidden/b",
            "COM\u{b9}x",
            "console.log",
            "com10",
            "a.b/c d",
            "nul1",
            "~user",
            "a~b.txt",
            "a~.txt",
            "notes.tx~1",
        ] {
            assert_eq!(check_path_value_on(value, true, true), Ok(()), "{value:?}");
        }
    }

    /// On Unix those are ordinary file names: nothing changes there.
    #[test]
    fn backslashes_colons_and_device_names_are_plain_names_on_unix() {
        for value in [
            "..\\..\\x",
            "C:\\x",
            "\\\\server\\share",
            "con",
            "a/NUL.txt",
            "a:b",
        ] {
            assert_eq!(check_path_value_on(value, true, false), Ok(()), "{value:?}");
        }
        assert!(check_path_value_on("a/../b", true, false).is_err());
    }
}
