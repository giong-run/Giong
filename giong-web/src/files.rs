//! Files over HTTP: a directory of static files, or one file a handler
//! chose.
//!
//! ```no_run
//! use giong_web::files::Dir;
//! use giong_web::Router;
//!
//! // GET /assets/site.css answers with public/site.css.
//! let app = Router::new()
//!     .get("/assets/{*path}", Dir::new("public").route())
//!     .build(());
//! # let _ = app;
//! ```
//!
//! A handler that decides who may have a file, or which one it is, answers
//! with [`Dir::send`], for a path that comes from outside the program, or
//! with [`send`], for one the program names itself:
//!
//! ```no_run
//! use giong_web::{files, Error, Req, Response};
//!
//! // GET /invoices/{id}
//! async fn invoice(req: Req) -> Result<Response, Error> {
//!     let id: u64 = req.param("id")?;
//!     // ... is it theirs?
//!     let resp = files::send(&req, format!("/srv/invoices/{id}.pdf")).await?;
//!     Ok(resp.header("Content-Disposition", "attachment; filename=\"invoice.pdf\""))
//! }
//! ```
//!
//! # What is answered
//!
//! * **Caching.** An answer carries an `ETag` and `Last-Modified`, made of
//!   the file's modification time and length, and `Cache-Control: no-cache`:
//!   a browser keeps its copy and asks each time whether it still holds,
//!   which `304 Not Modified` answers without the file. For files whose name
//!   changes with their content, [`Dir::cache_control`] saves the asking. A
//!   file dated 1980 or before gets neither: that is no date but what some
//!   build tools write to make archives repeatable, and it would hold for
//!   every version of the file.
//! * **Ranges.** A download that broke off goes on where it stopped, and a
//!   video can be sought in: `Range` is answered with `206 Partial Content`,
//!   or with `416` (`GIONG-E1223`) past the end of the file. `If-Range` is
//!   observed, so that no client joins the halves of two versions: a part is
//!   sent for the `ETag` of the file as it is, and the whole file for any
//!   other, or for a date, which cannot tell versions of one second apart. A
//!   request for several ranges at once gets the whole file, as RFC 9110
//!   allows.
//! * **Preconditions.** `If-Match` and `If-Unmodified-Since` are answered
//!   with `412` (`GIONG-E1224`) when the file has changed.
//! * **Types.** `Content-Type` comes from the name's extension, with
//!   `X-Content-Type-Options: nosniff`, so that a browser does not make a
//!   page of an upload that looks like one. An extension it does not know is
//!   `application/octet-stream`.
//!
//! A large file goes from the kernel's page cache to the socket
//! ([`Body::file_range`]). Under the
//! [`Compression`](crate::middleware::Compression) middleware, text of up to
//! 1 MiB is read and compressed instead, for each request that accepts gzip.
//!
//! Replace a file by renaming a new one over it: whoever is downloading the
//! old one then gets it to the end.

use std::cell::RefCell;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use giong::error::Code;
use giong::fs::{File, Metadata, Root};

use crate::log::civil_from_days;
use crate::middleware::compressible;
use crate::{Body, Error, Req, Request, Response};

/// Files up to this long are read into the answer and leave with its head in
/// one write; from here on `sendfile` costs less (bench/results/static-files).
const IN_MEMORY: u64 = 16 * 1024;
/// Text up to this long is read when the `Compression` middleware waits for
/// it. Every download in progress holds its file, so this bounds what many
/// at once take.
const TO_COMPRESS: u64 = 1024 * 1024;
/// How long a directory held open is taken for the one its path names. A
/// deployment that switches a link to a new release is seen after that.
const ROOT_FOR: Duration = Duration::from_secs(1);
/// What a browser does with a file unless told otherwise: keep it, and ask
/// each time whether it still holds.
const REVALIDATE: &str = "no-cache";
/// 1981-01-01 in Unix time. ZIP files begin in 1980, and tools that make
/// builds repeatable date every file then, or in 1970.
const FIRST_REAL_DATE: u64 = 347_155_200;

/// Answers `req` with the file at `path`, which the program chose: `path` is
/// opened as it is, wherever it leads. For a path from the request, use
/// [`Dir::send`].
///
/// The answer is a `200`, `206` or `304` (see [the module](self)); headers
/// can be added to it.
///
/// Cancel safe: it changes nothing.
///
/// # Errors
///
/// * `404` (`GIONG-E1222`) when there is no file at `path`, or it cannot be
///   read; the cause goes to the log.
/// * `416` (`GIONG-E1223`) when the range asked for starts past its end.
/// * `412` (`GIONG-E1224`) when the client asked for a version that is gone.
pub async fn send<S>(req: &Req<S>, path: impl AsRef<Path>) -> Result<Response, Error> {
    let path = path.as_ref();
    let file = File::open(path).await.map_err(not_opened)?;
    let meta = file.metadata().await?;
    if !meta.is_file() {
        return Err(no_file().with_source("it is not a regular file"));
    }
    answer(req, file, &meta, path, REVALIDATE).await
}

/// A directory of files to serve, such as `public` or the `dist` of a
/// frontend.
///
/// Nothing outside of it is ever sent. Paths are opened beneath a
/// [`Root`], which refuses `..`, absolute paths and
/// **symbolic links**, wherever they point. Files and directories whose name
/// starts with a `.` (`.env`, `.git`) are answered as if they were not there,
/// except `/.well-known`; so is a directory without an index file: its
/// contents are never listed. Keep it to files and directories: opening a
/// named pipe waits for its writer.
///
/// A single-page application, whose own router handles paths that are no
/// files, beside an API:
///
/// ```no_run
/// use giong_web::files::Dir;
/// use giong_web::{Error, Req, Response, Router};
///
/// async fn users(_req: Req) -> Result<Response, Error> {
///     # Ok(Response::new(204))
/// }
///
/// // Their names have a hash of their content in them.
/// let assets = Dir::new("dist/assets").cache_control("public, max-age=31536000, immutable");
/// let site = Dir::new("dist").fallback("index.html").route();
/// let app = Router::new()
///     .get("/api/users", users)
///     .get("/assets/{*path}", assets.route())
///     .get("/", site.clone())
///     .get("/{*path}", site)
///     .build(());
/// # let _ = app;
/// ```
#[derive(Debug)]
pub struct Dir {
    path: PathBuf,
    cache_control: String,
    fallback: Option<String>,
    hidden: bool,
    /// The directory, and when it was opened.
    root: RefCell<Option<(Rc<Root>, Instant)>>,
}

impl Dir {
    /// The directory at `path`, relative to the one the program runs in
    /// unless it is absolute. `path` itself may be a link; one that is
    /// switched to another directory is seen within a second.
    ///
    /// It is opened when the first file is asked for. While it does not
    /// exist, requests are answered with a `500` whose logged cause
    /// (`GIONG-E1213`) names it. On Windows it cannot be renamed or removed
    /// from then on while the program runs; its files can.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            cache_control: REVALIDATE.into(),
            fallback: None,
            hidden: false,
            root: RefCell::new(None),
        }
    }

    /// The `Cache-Control` of every file (default `no-cache`: kept, and
    /// asked about each time).
    ///
    /// `public, max-age=31536000, immutable` is for files that never change
    /// under their name, such as `app.3f9a0c1e.js`. On any other, browsers go
    /// on with the old version for as long as it says.
    ///
    /// # Panics
    ///
    /// Panics if `value` has a control character.
    #[track_caller]
    pub fn cache_control(mut self, value: impl Into<String>) -> Self {
        let value = value.into();
        assert!(
            crate::header::is_value(&value),
            "giong-web: invalid Cache-Control {value:?}"
        );
        self.cache_control = value;
        self
    }

    /// The file, beneath the directory, that [`route`](Self::route) answers
    /// with where there is none, for a single-page application whose own
    /// router then shows the page.
    ///
    /// Only for a request that asks for a page (`Accept` names `text/html`,
    /// as it does when a user goes to an address). A script or an image that
    /// is missing stays a `404`: answered with a page, it would fail in ways
    /// that are harder to read.
    pub fn fallback(mut self, file: impl Into<String>) -> Self {
        self.fallback = Some(file.into());
        self
    }

    /// Whether files and directories whose name starts with a `.` are
    /// served (default `false`).
    pub fn hidden(mut self, on: bool) -> Self {
        self.hidden = on;
        self
    }

    /// Answers `req` with the file at `path` beneath the directory, for a
    /// handler that checks something first. `path` may come from the
    /// request.
    ///
    /// ```no_run
    /// use giong_web::files::Dir;
    /// use giong_web::{Error, Req, Response};
    ///
    /// struct App {
    ///     uploads: Dir,
    /// }
    ///
    /// // GET /uploads/{name}
    /// async fn upload(req: Req<App>) -> Result<Response, Error> {
    ///     if req.cookie("session").is_none() {
    ///         return Err(Error::unauthorized("no_session", "sign in first"));
    ///     }
    ///     let name: String = req.param("name")?;
    ///     req.state().uploads.send(&req, &name).await
    /// }
    /// ```
    ///
    /// Cancel safe: it changes nothing.
    ///
    /// # Errors
    ///
    /// As for [`send`]; a path that leads outside the directory is a `404`
    /// too, and so is a directory.
    pub async fn send<S>(&self, req: &Req<S>, path: &str) -> Result<Response, Error> {
        match self.find(path).await? {
            Found::File(file, meta) => {
                answer(req, file, &meta, Path::new(path), &self.cache_control).await
            }
            Found::Directory => Err(no_file().with_source("it is a directory")),
        }
    }

    /// The handler that serves the directory, for a `GET` route.
    ///
    /// The path beneath the directory is the route's last parameter, as a
    /// rule a catch-all: `/assets/{*path}`. A route without one, such as `/`,
    /// answers with the directory's `index.html`, and so does a path that
    /// ends in `/`. A path that names a directory without its `/` is
    /// redirected to the one with it, so that the links in its page work.
    pub fn route<S: 'static>(self) -> impl Fn(Req<S>) -> RouteFuture + Clone + 'static {
        let dir = Rc::new(self);
        move |req: Req<S>| {
            let dir = dir.clone();
            Box::pin(async move { dir.serve(&req).await })
        }
    }

    async fn serve<S>(&self, req: &Req<S>) -> Result<Response, Error> {
        let path: String = match req.last_param() {
            Some(name) => req.param(name)?,
            None => String::new(),
        };
        let answered = if path.is_empty() || path.ends_with('/') {
            self.send(req, &format!("{path}index.html")).await
        } else {
            match self.find(&path).await {
                Ok(Found::File(file, meta)) => {
                    return answer(req, file, &meta, Path::new(&path), &self.cache_control).await
                }
                Ok(Found::Directory) => return Ok(with_slash(req)),
                Err(e) => Err(e),
            }
        };
        match (answered, &self.fallback) {
            (Err(e), Some(page)) if e.status() == 404 && wants_a_page(req) => {
                // Another request for this path may get the `404`.
                Ok(self.send(req, page).await?.header("Vary", "Accept"))
            }
            (answered, _) => answered,
        }
    }

    /// Opens what is at `path`.
    async fn find(&self, path: &str) -> Result<Found, Error> {
        crate::req::check_path_value(path, true).map_err(|why| no_file().with_source(why))?;
        if !self.hidden && is_hidden(path) {
            return Err(no_file().with_source("its name starts with a `.` (Dir::hidden)"));
        }
        let root = self.root().await?;
        let file = match root.open(path).await {
            Ok(file) => file,
            // Windows opens no directory as a file.
            Err(e) if cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied => {
                return match root.metadata(path).await {
                    Ok(meta) if meta.is_dir() => Ok(Found::Directory),
                    _ => Err(not_opened(e)),
                }
            }
            Err(e) => return Err(not_opened(e)),
        };
        let meta = file.metadata().await?;
        if meta.is_file() {
            Ok(Found::File(file, meta))
        } else if meta.is_dir() {
            Ok(Found::Directory)
        } else {
            Err(no_file().with_source("it is not a regular file"))
        }
    }

    /// The directory, opened anew once in a while.
    async fn root(&self) -> Result<Rc<Root>, Error> {
        if let Some((root, since)) = &*self.root.borrow() {
            if since.elapsed() < ROOT_FOR {
                return Ok(root.clone());
            }
        }
        let root = Root::new(&self.path).await.map_err(|e| {
            Error::internal(giong::error::Error::new(
                Code::WebConfig,
                format!(
                    "giong_web::files::Dir: cannot open the directory {}: {e}",
                    self.path.display()
                ),
                "create it, or give Dir::new the right path: one that is not absolute starts at \
                 the directory the program runs in.",
            ))
        })?;
        let root = Rc::new(root);
        *self.root.borrow_mut() = Some((root.clone(), Instant::now()));
        Ok(root)
    }
}

/// What [`Dir::route`]'s handler returns.
type RouteFuture = std::pin::Pin<Box<dyn Future<Output = Result<Response, Error>>>>;

enum Found {
    File(File, Metadata),
    Directory,
}

/// `307` to the same path with a `/` at its end. Relative, so that it holds
/// behind a proxy that cut a prefix off the path, and names no other host.
fn with_slash<S>(req: &Req<S>) -> Response {
    let name = req.path().rsplit('/').next().unwrap_or("");
    let query = req.query_string();
    let (mark, query) = query.map_or(("", ""), |q| ("?", q));
    // `./`, or a name with a `:` would be read as a scheme.
    Response::redirect(307, format!("./{name}/{mark}{query}"))
}

fn is_hidden(path: &str) -> bool {
    let separator = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let path = path.strip_prefix(".well-known/").unwrap_or(path);
    path.split(separator).any(|name| name.starts_with('.'))
}

fn wants_a_page<S>(req: &Req<S>) -> bool {
    let html = |range: &str| {
        let mime = range.split(';').next().unwrap_or("").trim();
        mime.eq_ignore_ascii_case("text/html")
    };
    let accept = req.header_str("accept").unwrap_or("");
    accept.split(',').any(html)
}

fn no_file() -> Error {
    Error::coded(404, Code::WebNoSuchFile, "there is no such file")
}

/// The answer for a file that did not open: `404` for one that is not
/// there or not to be had, `500` when the machine is at fault.
fn not_opened(e: io::Error) -> Error {
    // What `io::ErrorKind` has no stable name for in Rust 1.80.
    #[cfg(windows)]
    // ERROR_INVALID_NAME, ERROR_BAD_PATHNAME, ERROR_FILENAME_EXCED_RANGE,
    // ERROR_DIRECTORY.
    let absent = [123, 161, 206, 267];
    #[cfg(target_os = "linux")]
    // ENOTDIR, ENAMETOOLONG, ELOOP.
    let absent = [20, 36, 40];
    #[cfg(not(any(windows, target_os = "linux")))]
    let absent = [20, 63, 62];
    let absent = e.raw_os_error().is_some_and(|code| absent.contains(&code))
        || matches!(
            e.kind(),
            io::ErrorKind::NotFound
                | io::ErrorKind::PermissionDenied
                // A NUL in the path.
                | io::ErrorKind::InvalidInput
        );
    if absent {
        no_file().with_source(e)
    } else {
        Error::from(e)
    }
}

/// The answer to `req` with `file`, whose name `path` gives its type.
async fn answer<S>(
    req: &Req<S>,
    file: File,
    meta: &Metadata,
    path: &Path,
    cache_control: &str,
) -> Result<Response, Error> {
    let version = Version::of(meta);
    let len = meta.len();
    let part =
        match conditions(req.http(), version.as_ref(), len) {
            Answer::File(part) => part,
            Answer::NotModified => {
                return Ok(version_headers(
                    Response::new(304),
                    version.as_ref(),
                    cache_control,
                ))
            }
            Answer::Changed => return Err(Error::coded(
                412,
                Code::WebFileChanged,
                "the file is not the version the request asks for; get it without If-Match and \
                 If-Unmodified-Since",
            )),
            Answer::PastTheEnd => {
                return Err(Error::coded(
                    416,
                    Code::WebRangeNotSatisfiable,
                    format!("the file has {len} bytes, and the range starts past them"),
                )
                .with_header("Content-Range", format!("bytes */{len}")))
            }
        };
    let (status, start, n) = match part {
        Some((start, end)) => (206, start, end - start + 1),
        None => (200, 0, len),
    };
    let content_type = content_type(path);
    let mut resp = Response::new(status)
        .header("Content-Type", content_type)
        .header("X-Content-Type-Options", "nosniff")
        .header("Accept-Ranges", "bytes");
    resp = version_headers(resp, version.as_ref(), cache_control);
    if let Some((start, end)) = part {
        resp = resp.header("Content-Range", format!("bytes {start}-{end}/{len}"));
    }
    let compressed =
        part.is_none() && n <= TO_COMPRESS.min(req.gzip_up_to as u64) && compressible(content_type);
    let body = if n <= IN_MEMORY || compressed {
        read(&file, start, n as usize).await?.into()
    } else {
        Body::file_range(file, start, n)
    };
    Ok(resp.body(body))
}

fn version_headers(resp: Response, version: Option<&Version>, cache_control: &str) -> Response {
    let resp = resp.header("Cache-Control", cache_control);
    match version {
        Some(v) => resp
            .header("ETag", &v.etag)
            .header("Last-Modified", http_date(v.modified)),
        None => resp,
    }
}

/// `n` bytes of `file` from `start`.
async fn read(file: &File, start: u64, n: usize) -> Result<Vec<u8>, Error> {
    let mut data = Vec::with_capacity(n);
    while data.len() < n {
        let piece = Vec::with_capacity(n - data.len());
        let (res, piece) = file.read_at(piece, start + data.len() as u64).await;
        if res? == 0 {
            return Err(Error::internal(
                "the file became shorter while it was read; replace files by renaming a new one \
                 over them",
            ));
        }
        if data.is_empty() {
            data = piece;
        } else {
            data.extend_from_slice(&piece);
        }
    }
    // The capacity a buffer got may be more than was asked for.
    data.truncate(n);
    Ok(data)
}

/// What tells one version of a file from another.
struct Version {
    /// Strong: with its quotes.
    etag: String,
    /// Seconds since 1970.
    modified: u64,
}

impl Version {
    /// `None` for a file whose date says nothing.
    fn of(meta: &Metadata) -> Option<Self> {
        let since = meta.modified().duration_since(UNIX_EPOCH).ok()?;
        let modified = since.as_secs();
        (modified >= FIRST_REAL_DATE).then(|| Self {
            etag: format!("\"{:x}-{:x}\"", since.as_nanos(), meta.len()),
            modified,
        })
    }
}

/// What a request's conditions and range make of the answer.
#[derive(Debug, PartialEq)]
enum Answer {
    /// The file, or the part from its first to its last byte.
    File(Option<(u64, u64)>),
    NotModified,
    Changed,
    PastTheEnd,
}

/// RFC 9110, section 13.2.2, in its order.
fn conditions(req: &Request, version: Option<&Version>, len: u64) -> Answer {
    if !matches!(req.method(), "GET" | "HEAD") {
        return Answer::File(None);
    }
    let date = |name| req.header_str(name).and_then(parse_http_date);
    let modified = version.map(|v| v.modified);

    if req.header("if-match").is_some() {
        if !names_version(req, "if-match", version, false) {
            return Answer::Changed;
        }
    } else if let (Some(date), Some(modified)) = (date("if-unmodified-since"), modified) {
        if modified > date {
            return Answer::Changed;
        }
    }
    if req.header("if-none-match").is_some() {
        if names_version(req, "if-none-match", version, true) {
            return Answer::NotModified;
        }
    } else if let (Some(date), Some(modified)) = (date("if-modified-since"), modified) {
        if modified <= date {
            return Answer::NotModified;
        }
    }

    let range = match req.header_str("range") {
        Some(range) if req.method() == "GET" => range,
        _ => return Answer::File(None),
    };
    if req.header("if-range").is_some() {
        // Only the tag counts. A date cannot tell two versions of one second
        // apart, nor the file from what the `Compression` middleware made of
        // it: the part would then go on from the wrong bytes. A client has
        // the tag wherever it has the date, and must then send the tag.
        let asked = req.header_str("if-range");
        if !version.is_some_and(|v| asked == Some(&v.etag)) {
            return Answer::File(None);
        }
    }
    if len == 0 {
        // Some clients ask for a range each time, only to bound what they
        // get. No range of an empty file can be had, and all of it is within
        // any bound.
        return Answer::File(None);
    }
    parse_range(range, len)
}

/// Whether the header `name`, a list of entity tags or `*`, names `version`.
/// A weak tag, as the `Compression` middleware makes them, counts only with
/// `weak`.
fn names_version(req: &Request, name: &str, version: Option<&Version>, weak: bool) -> bool {
    let named = |tag: &str| {
        let tag = tag.trim_matches([' ', '\t']);
        let tag = match tag.strip_prefix("W/") {
            Some(opaque) if weak => opaque,
            _ => tag,
        };
        // Ours has no comma, so cutting at commas cannot cut it.
        tag == "*" || version.is_some_and(|v| v.etag == tag)
    };
    req.headers()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .filter_map(|(_, value)| std::str::from_utf8(value).ok())
        .any(|value| value.split(',').any(named))
}

/// `Range: bytes=...` for a file of `len` bytes. One that is not valid, of
/// another unit or of several parts is as if it were not there.
fn parse_range(value: &str, len: u64) -> Answer {
    let whole = Answer::File(None);
    let Some((unit, range)) = value.split_once('=') else {
        return whole;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return whole;
    }
    let Some((first, last)) = range.trim().split_once('-') else {
        return whole;
    };
    // `None` for what is not a number; one too large for a u64 is past the
    // end of any file.
    let number = |s: &str| {
        let digits = !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| s.parse().unwrap_or(u64::MAX))
    };
    let (start, end) = match (first, last) {
        // The last so many bytes.
        ("", n) => match number(n) {
            Some(0) => return Answer::PastTheEnd,
            Some(n) => (len.saturating_sub(n), u64::MAX),
            None => return whole,
        },
        (first, "") => match number(first) {
            Some(first) => (first, u64::MAX),
            None => return whole,
        },
        (first, last) => match (number(first), number(last)) {
            (Some(first), Some(last)) if first <= last => (first, last),
            _ => return whole,
        },
    };
    if start >= len {
        return Answer::PastTheEnd;
    }
    Answer::File(Some((start, end.min(len - 1))))
}

/// Panics if what `req`'s headers ask of a file cannot be answered; for the
/// randomised tests and the fuzz targets.
#[cfg(any(test, fuzzing))]
#[cfg_attr(not(feature = "serde"), allow(dead_code))]
pub(crate) fn check(req: &Request) {
    let version = Version {
        etag: "\"5-a\"".into(),
        modified: 784_111_777,
    };
    for len in [0, 1, 10, u64::MAX] {
        for version in [None, Some(&version)] {
            let conditional = req
                .headers()
                .any(|(n, _)| n.get(..3).is_some_and(|n| n.eq_ignore_ascii_case("if-")));
            match conditions(req, version, len) {
                Answer::File(None) => {}
                Answer::File(Some((start, end))) => {
                    assert!(start <= end && end < len, "{start}-{end}/{len}");
                    assert!(req.header("range").is_some());
                }
                Answer::NotModified | Answer::Changed => assert!(conditional),
                Answer::PastTheEnd => assert!(len > 0 && req.header("range").is_some()),
            }
        }
    }
    for name in ["if-modified-since", "if-unmodified-since"] {
        // A date that is read is one that is written, a leap second aside.
        let date = req.header_str(name).map(str::trim);
        if let Some((date, secs)) = date.and_then(|d| Some((d, parse_http_date(d)?))) {
            assert!(
                http_date(secs) == date || date.ends_with(":60 GMT"),
                "{date}"
            );
        }
    }
}

const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `Sun, 06 Nov 1994 08:49:37 GMT` (RFC 9110, IMF-fixdate).
fn http_date(secs: u64) -> String {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (y, m, d) = civil_from_days(days as i64);
    format!(
        "{}, {d:02} {} {y:04} {:02}:{:02}:{:02} GMT",
        DAYS[(days % 7) as usize],
        MONTHS[m as usize - 1],
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// The seconds since 1970 of what [`http_date`] writes. `None` for anything
/// else, the two date formats that were obsolete in 1999 included: the
/// condition is then left out, as RFC 9110 has it for a date that is not
/// valid.
fn parse_http_date(date: &str) -> Option<u64> {
    let (_, rest) = date.trim().split_once(", ")?;
    let mut parts = rest.split(' ');
    let mut next = || parts.next();
    let (d, m, y, time, zone) = (next()?, next()?, next()?, next()?, next()?);
    let number = |s: &str, len: usize| -> Option<u64> {
        let digits = s.len() == len && s.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| s.parse().ok())?
    };
    let month = MONTHS.iter().position(|name| *name == m)? as u64 + 1;
    let (d, y) = (number(d, 2)?, number(y, 4)?);
    let mut time = time.split(':');
    let mut next = || number(time.next()?, 2);
    let (hour, minute, second) = (next()?, next()?, next()?);
    if zone != "GMT" || y < 1970 || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days since 1970-01-01 (Howard Hinnant's algorithm).
    let y = if month <= 2 { y - 1 } else { y };
    let (era, yoe) = (y / 400, y % 400);
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + d.checked_sub(1)?;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second;
    // A day the month does not have, or a name that is not the day's.
    (second == 60 || http_date(secs) == date.trim()).then_some(secs)
}

/// The type a name's extension stands for.
fn content_type(path: &Path) -> &'static str {
    const UNKNOWN: &str = "application/octet-stream";
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return UNKNOWN;
    };
    let mut lower = [0; 11];
    let Some(lower) = lower.get_mut(..ext.len()) else {
        return UNKNOWN;
    };
    lower.copy_from_slice(ext.as_bytes());
    lower.make_ascii_lowercase();
    match &*lower {
        b"html" | b"htm" => "text/html; charset=utf-8",
        b"css" => "text/css; charset=utf-8",
        b"js" | b"mjs" | b"cjs" => "text/javascript; charset=utf-8",
        b"txt" | b"text" | b"log" => "text/plain; charset=utf-8",
        b"md" | b"markdown" => "text/markdown; charset=utf-8",
        b"csv" => "text/csv; charset=utf-8",
        b"ics" => "text/calendar; charset=utf-8",
        b"vtt" => "text/vtt; charset=utf-8",
        b"json" | b"map" => "application/json",
        b"jsonld" => "application/ld+json",
        b"geojson" => "application/geo+json",
        b"webmanifest" => "application/manifest+json",
        b"xml" => "application/xml",
        b"xhtml" => "application/xhtml+xml",
        b"rss" => "application/rss+xml",
        b"atom" => "application/atom+xml",
        b"yaml" | b"yml" => "application/yaml",
        b"wasm" => "application/wasm",
        b"svg" => "image/svg+xml",
        b"png" => "image/png",
        b"apng" => "image/apng",
        b"jpg" | b"jpeg" => "image/jpeg",
        b"gif" => "image/gif",
        b"webp" => "image/webp",
        b"avif" => "image/avif",
        b"ico" => "image/x-icon",
        b"bmp" => "image/bmp",
        b"tif" | b"tiff" => "image/tiff",
        b"heic" => "image/heic",
        b"jxl" => "image/jxl",
        b"woff" => "font/woff",
        b"woff2" => "font/woff2",
        b"ttf" => "font/ttf",
        b"otf" => "font/otf",
        b"mp3" => "audio/mpeg",
        b"m4a" => "audio/mp4",
        b"aac" => "audio/aac",
        b"flac" => "audio/flac",
        b"wav" => "audio/wav",
        b"oga" | b"ogg" | b"opus" => "audio/ogg",
        b"weba" => "audio/webm",
        b"mid" | b"midi" => "audio/midi",
        b"mp4" | b"m4v" => "video/mp4",
        b"webm" => "video/webm",
        b"ogv" => "video/ogg",
        b"mov" => "video/quicktime",
        b"mkv" => "video/matroska",
        b"avi" => "video/x-msvideo",
        b"mpg" | b"mpeg" => "video/mpeg",
        b"ts" => "video/mp2t",
        b"m3u8" => "application/vnd.apple.mpegurl",
        b"mpd" => "application/dash+xml",
        b"pdf" => "application/pdf",
        b"rtf" => "application/rtf",
        b"epub" => "application/epub+zip",
        b"doc" => "application/msword",
        b"xls" => "application/vnd.ms-excel",
        b"ppt" => "application/vnd.ms-powerpoint",
        b"docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        b"xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        b"pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        b"odt" => "application/vnd.oasis.opendocument.text",
        b"ods" => "application/vnd.oasis.opendocument.spreadsheet",
        b"odp" => "application/vnd.oasis.opendocument.presentation",
        b"zip" => "application/zip",
        b"gz" | b"tgz" => "application/gzip",
        b"zst" => "application/zstd",
        b"bz2" => "application/x-bzip2",
        b"xz" => "application/x-xz",
        b"7z" => "application/x-7z-compressed",
        b"rar" => "application/vnd.rar",
        b"tar" => "application/x-tar",
        _ => UNKNOWN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_written_and_read_back() {
        for (secs, text) in [
            (784_111_777, "Sun, 06 Nov 1994 08:49:37 GMT"),
            (951_782_400, "Tue, 29 Feb 2000 00:00:00 GMT"),
            (1_709_251_199, "Thu, 29 Feb 2024 23:59:59 GMT"),
            (4_102_444_799, "Thu, 31 Dec 2099 23:59:59 GMT"),
        ] {
            assert_eq!(http_date(secs), text);
            assert_eq!(parse_http_date(text), Some(secs));
        }
        // Every day of 60 years.
        for day in 0..22_000 {
            let secs = day * 86_400 + day % 86_400;
            assert_eq!(parse_http_date(&http_date(secs)), Some(secs), "{day}");
        }
        for text in [
            "",
            "0",
            "Sun, 06 Nov 1994 08:49:37 UTC",
            "Mon, 06 Nov 1994 08:49:37 GMT",
            "Thu, 30 Feb 2024 00:00:00 GMT",
            "Thu, 00 Feb 2024 00:00:00 GMT",
            "Sun, 6 Nov 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 24:49:37 GMT",
            "Sun, 06 Nov 0000 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            assert_eq!(parse_http_date(text), None, "{text:?}");
        }
    }

    #[test]
    fn ranges() {
        let part = |start, end| Answer::File(Some((start, end)));
        let whole = || Answer::File(None);
        for (value, expected) in [
            ("bytes=0-0", part(0, 0)),
            ("bytes=2-5", part(2, 5)),
            ("Bytes = 2-5 ", part(2, 5)),
            ("bytes=2-", part(2, 9)),
            ("bytes=2-99999999999999999999999", part(2, 9)),
            ("bytes=-3", part(7, 9)),
            ("bytes=-30", part(0, 9)),
            ("bytes=9-", part(9, 9)),
            ("bytes=10-", Answer::PastTheEnd),
            ("bytes=99999999999999999999999-", Answer::PastTheEnd),
            ("bytes=-0", Answer::PastTheEnd),
            ("bytes=5-2", whole()),
            ("bytes=-", whole()),
            ("bytes=", whole()),
            ("bytes", whole()),
            ("bytes=+1-2", whole()),
            ("bytes=1-2x", whole()),
            ("bytes=0-1,3-4", whole()),
            ("lines=1-2", whole()),
        ] {
            assert_eq!(parse_range(value, 10), expected, "{value}");
        }
        assert_eq!(parse_range("bytes=0-", 0), Answer::PastTheEnd);
        assert_eq!(parse_range("bytes=-5", 0), Answer::PastTheEnd);
        assert_eq!(parse_range("bytes=0-", u64::MAX), part(0, u64::MAX - 1));
    }

    #[test]
    fn hidden_names() {
        for path in [
            ".env",
            "a/.git/config",
            "a/.b",
            ".well-known/.x",
            ".well-knownx/a",
        ] {
            assert!(is_hidden(path), "{path}");
        }
        for path in ["", "a.b", "a/b.", ".well-known/acme-challenge/x"] {
            assert!(!is_hidden(path), "{path}");
        }
    }

    #[test]
    fn types_come_from_the_extension() {
        let of = |name: &str| content_type(Path::new(name));
        assert_eq!(of("a/index.HTML"), "text/html; charset=utf-8");
        assert_eq!(of("app.3f9a.js"), "text/javascript; charset=utf-8");
        assert_eq!(of("site.webmanifest"), "application/manifest+json");
        for unknown in ["LICENSE", "a.", ".html", "a.averylongextension", "a.é"] {
            assert_eq!(of(unknown), "application/octet-stream", "{unknown}");
        }
    }
}
