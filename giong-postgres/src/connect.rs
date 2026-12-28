//! Opening a connection: the socket, TLS, the startup message and
//! authentication.

use std::io;
use std::net::Shutdown;
use std::ops::{Deref, Range};
use std::time::Duration;

use crate::secret::{Wipe, Wiped};
use giong::net::{Keepalive, TcpStream, UnixStream};
use giong::RecvBuf;
#[cfg(feature = "tls")]
use giong_tls::TlsStream;

use crate::auth::{md5_password, Scram};
use crate::config::{AuthMethod, Config, Host, TargetSessionAttrs};
use crate::error::{DbError, Error, ErrorKind};
use crate::protocol::{self, frame, parse_backend, Backend};

/// A dead peer is noticed after about a minute: keepalive probes start after
/// 30 s of silence and give up after three more 10 s apart, and data the
/// server has not acknowledged for 60 s fails the connection.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const KEEPALIVE_RETRIES: u32 = 3;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const USER_TIMEOUT: Duration = Duration::from_secs(60);

/// Free room asked of the read buffer before each receive: replies that
/// arrive together are taken in one receive up to this much.
const READ_ROOM: usize = 64 * 1024;

/// The socket under a connection.
pub(crate) enum Stream {
    Tcp(TcpStream),
    Unix(UnixStream),
    #[cfg(feature = "tls")]
    Tls(Box<TlsStream>),
}

/// Received bytes, from whichever socket.
pub(crate) enum Chunk {
    Pooled(RecvBuf),
    #[cfg(feature = "tls")]
    Owned(Vec<u8>),
}

impl Deref for Chunk {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Chunk::Pooled(b) => b,
            #[cfg(feature = "tls")]
            Chunk::Owned(v) => v,
        }
    }
}

impl Stream {
    /// The next bytes; empty at the end of the stream. Cancel safe.
    pub(crate) async fn recv(&self) -> io::Result<Chunk> {
        match self {
            Stream::Tcp(s) => s.recv().await.map(Chunk::Pooled),
            Stream::Unix(s) => s.recv().await.map(Chunk::Pooled),
            #[cfg(feature = "tls")]
            Stream::Tls(s) => s.recv().await.map(|r| Chunk::Owned(r.into_vec())),
        }
    }

    /// Receives more bytes into `buf`; `Ok(0)` at the end of the stream.
    ///
    /// On plain TCP and Unix sockets the kernel writes straight into `buf`'s
    /// storage (a one-off receive), which saves copying every byte out of a
    /// pooled buffer. Not cancel safe there: dropping the future loses the
    /// bytes in flight and leaves `buf` empty, so it is only for a loop that
    /// owns the connection, and drops `buf` along with the future.
    pub(crate) async fn read_into(&self, buf: &mut ReadBuf) -> io::Result<usize> {
        let tail = match self {
            Stream::Tcp(_) | Stream::Unix(_) => buf.lend(READ_ROOM),
            #[cfg(feature = "tls")]
            Stream::Tls(_) => {
                let chunk = self.recv().await?;
                buf.extend(&chunk);
                return Ok(chunk.len());
            }
        };
        let (result, tail) = match self {
            Stream::Tcp(s) => s.read(tail).await,
            Stream::Unix(s) => s.read(tail).await,
            #[cfg(feature = "tls")]
            Stream::Tls(_) => unreachable!("only sockets read in place"),
        };
        let n = giong::IoBuf::len(&tail);
        buf.filled(tail);
        result.map(|_| n)
    }

    pub(crate) async fn write_all(&self, buf: Vec<u8>) -> (io::Result<()>, Vec<u8>) {
        match self {
            Stream::Tcp(s) => s.write_all(buf).await,
            Stream::Unix(s) => s.write_all(buf).await,
            #[cfg(feature = "tls")]
            Stream::Tls(s) => s.write_all(buf).await,
        }
    }

    /// Shuts the socket down in `how`, which also wakes a task waiting in
    /// `recv`.
    pub(crate) fn shutdown(&self, how: Shutdown) {
        let _ = match self {
            Stream::Tcp(s) => s.shutdown(how),
            Stream::Unix(s) => s.shutdown(how),
            #[cfg(feature = "tls")]
            Stream::Tls(s) => s.tcp().shutdown(how),
        };
    }

    /// Gives back what a TLS connection can build again on its next record
    /// (its expanded record keys, about 1.1 KiB): the pool's connection has
    /// been idle a while. Nothing for TCP and Unix sockets.
    pub(crate) fn idle(&self) {
        #[cfg(feature = "tls")]
        if let Stream::Tls(s) = self {
            s.idle();
        }
    }
}

/// The free end of a [`ReadBuf`]'s storage, lent to a one-off receive: the
/// kernel writes after the bytes already there.
pub(crate) struct Tail {
    data: Vec<u8>,
    /// Where the free end starts: the length when lent.
    base: usize,
}

// SAFETY: the bytes are a `Vec`'s, on the heap, so they do not move when the
// value moves, and only the owner of the value can change them. `as_ptr` and
// `len` cover the bytes written after `base`.
unsafe impl giong::IoBuf for Tail {
    fn as_ptr(&self) -> *const u8 {
        self.data[self.base..].as_ptr()
    }
    fn len(&self) -> usize {
        self.data.len() - self.base
    }
}

// SAFETY: `as_mut_ptr` points at `base` in an allocation of
// `data.capacity()` bytes, so `capacity() = data.capacity() - base` bytes are
// writable from it; `set_init` marks only bytes the kernel wrote.
unsafe impl giong::IoBufMut for Tail {
    fn as_mut_ptr(&mut self) -> *mut u8 {
        // The inherent method, valid for the whole allocation.
        self.data.as_mut_ptr().wrapping_add(self.base)
    }
    fn capacity(&self) -> usize {
        self.data.capacity() - self.base
    }
    unsafe fn set_init(&mut self, n: usize) {
        // SAFETY: the caller promises the `n` bytes after `base` were
        // written, and they fit in the allocation (`n <= capacity()`).
        unsafe { self.data.set_len(self.base + n) }
    }
}

/// Bytes received and not yet taken apart into messages.
pub(crate) struct ReadBuf {
    data: Vec<u8>,
    start: usize,
    /// Bytes of an oversized message still to be thrown away as they arrive.
    skip: usize,
}

impl ReadBuf {
    pub(crate) fn new() -> Self {
        Self {
            data: Vec::with_capacity(8192),
            start: 0,
            skip: 0,
        }
    }

    #[cfg_attr(not(any(feature = "tls", fuzzing)), allow(dead_code))]
    pub(crate) fn extend(&mut self, mut chunk: &[u8]) {
        if self.skip > 0 {
            let n = self.skip.min(chunk.len());
            self.skip -= n;
            chunk = &chunk[n..];
        }
        self.make_room();
        self.data.extend_from_slice(chunk);
    }

    /// Lends the free end of the storage, with room for at least `want`
    /// bytes, to a receive that writes straight into it (no copy through a
    /// pooled buffer). Give it back with [`filled`](Self::filled).
    pub(crate) fn lend(&mut self, want: usize) -> Tail {
        self.make_room();
        if self.data.capacity() - self.data.len() < want {
            self.data.reserve(want);
        }
        let data = std::mem::take(&mut self.data);
        Tail {
            base: data.len(),
            data,
        }
    }

    /// Takes back the storage lent by [`lend`](Self::lend), with the bytes
    /// the receive wrote after what was there.
    pub(crate) fn filled(&mut self, tail: Tail) {
        let Tail { mut data, base } = tail;
        if self.skip > 0 {
            let n = self.skip.min(data.len() - base);
            self.skip -= n;
            data.drain(base..base + n);
        }
        self.data = data;
    }

    /// Drops the bytes already taken apart, when that is cheap.
    fn make_room(&mut self) {
        if self.start == self.data.len() {
            self.data.clear();
            self.start = 0;
        } else if self.start > 0 && self.start >= self.data.len() / 2 {
            self.data.drain(..self.start);
            self.start = 0;
        }
    }

    /// The next message's tag and total length, once its header is here.
    pub(crate) fn peek(&self) -> Result<Option<(u8, usize)>, Error> {
        frame(&self.data[self.start..])
    }

    /// The body of the message of total length `len` at the front, if all of
    /// it is here.
    pub(crate) fn body(&self, len: usize) -> Option<Range<usize>> {
        (self.data.len() - self.start >= len).then(|| self.start + 5..self.start + len)
    }

    pub(crate) fn bytes(&self, range: Range<usize>) -> &[u8] {
        &self.data[range]
    }

    pub(crate) fn consume(&mut self, len: usize) {
        self.start += len;
    }

    /// Throws away the message of total length `len` at the front, including
    /// the part that has not arrived yet.
    pub(crate) fn skip(&mut self, len: usize) {
        let here = (self.data.len() - self.start).min(len);
        self.start += here;
        self.skip = len - here;
    }
}

/// What the server said while the connection was being set up.
pub(crate) struct Startup {
    pub stream: Stream,
    pub buf: ReadBuf,
    pub params: Vec<(String, String)>,
    pub key: Option<(i32, i32)>,
    pub status: u8,
}

fn connect_error(config: &Config, message: impl std::fmt::Display, e: io::Error) -> Error {
    let target = config.target();
    // A capability grant that refused it says what to do.
    let message = match giong::grant::is_refusal(&e) {
        true => format!("cannot connect to {target}"),
        false => format!("cannot connect to {target}: {message}"),
    };
    Error::io(ErrorKind::Connect, message, e)
}

/// Opens the socket and, when the configuration asks for it, starts TLS.
pub(crate) async fn open(config: &Config) -> Result<Stream, Error> {
    match &config.host {
        Host::Unix(dir) => {
            let path = config.socket_path(dir);
            let stream = UnixStream::connect(&path).await.map_err(|e| {
                connect_error(
                    config,
                    "is the server running, and is this its socket directory?",
                    e,
                )
            })?;
            Ok(Stream::Unix(stream))
        }
        Host::Tcp(host) => {
            #[cfg(feature = "tls")]
            let tls = config.tls_connector()?;
            #[cfg(not(feature = "tls"))]
            config.check_plain()?;
            let tcp = TcpStream::connect((host.as_str(), config.port))
                .await
                .map_err(|e| connect_error(config, "is the server running and reachable?", e))?;
            tune(&tcp).map_err(|e| connect_error(config, "cannot set socket options", e))?;
            #[cfg(not(feature = "tls"))]
            return Ok(Stream::Tcp(tcp));
            #[cfg(feature = "tls")]
            match tls {
                None => Ok(Stream::Tcp(tcp)),
                Some(connector) => start_tls(config, host, tcp, connector).await,
            }
        }
    }
}

/// Asks the server for TLS on `tcp` and makes the handshake.
#[cfg(feature = "tls")]
async fn start_tls(
    config: &Config,
    host: &str,
    tcp: TcpStream,
    connector: giong_tls::TlsConnector,
) -> Result<Stream, Error> {
    let mut request = Vec::with_capacity(8);
    protocol::ssl_request(&mut request);
    let (sent, _) = tcp.write_all(request).await;
    sent.map_err(|e| connect_error(config, "sending the TLS request failed", e))?;
    let answer = tcp.recv().await.map_err(|e| {
        connect_error(
            config,
            "waiting for the answer to the TLS request failed",
            e,
        )
    })?;
    match &answer[..] {
        b"S" => {}
        b"N" => {
            return Err(Error::new(
                ErrorKind::Connect,
                format!(
                    "the server at {} does not accept TLS (ssl is off in its \
                             postgresql.conf); turn TLS on there, or add sslmode=disable to the \
                             URL if the network is trusted",
                    config.target()
                ),
            ))
        }
        [] => {
            return Err(Error::new(
                ErrorKind::Connect,
                format!(
                    "the server at {} closed the connection when asked for TLS",
                    config.target()
                ),
            ))
        }
        // A server must answer with exactly one byte: anything after
        // it would be read as if it had come through TLS
        // (CVE-2021-23222).
        _ => {
            return Err(Error::protocol(format!(
                "the server at {} answered the TLS request with {} bytes instead of one",
                config.target(),
                answer.len()
            )))
        }
    }
    drop(answer);
    let tls = connector
        .connect(host, tcp)
        .await
        .map_err(|e| connect_error(config, format!("the TLS handshake with {host} failed"), e))?;
    Ok(Stream::Tls(Box::new(tls)))
}

/// Turns off Nagle's algorithm (requests are written whole) and sets up
/// keepalive (and, on Linux, `TCP_USER_TIMEOUT`), so that a server that
/// vanished is noticed.
fn tune(tcp: &TcpStream) -> io::Result<()> {
    tcp.set_nodelay(true)?;
    tcp.set_keepalive(Some(Keepalive {
        idle: KEEPALIVE_IDLE,
        interval: KEEPALIVE_INTERVAL,
        retries: KEEPALIVE_RETRIES,
    }))?;
    #[cfg(target_os = "linux")]
    tcp.set_user_timeout(Some(USER_TIMEOUT))?;
    Ok(())
}

/// Reads until a whole message is buffered; returns its tag and body range.
async fn next_message(stream: &Stream, buf: &mut ReadBuf) -> Result<(u8, Range<usize>), Error> {
    loop {
        if let Some((tag, len)) = buf.peek()? {
            if len > 1 << 20 {
                return Err(Error::protocol(format!(
                    "the server sent a {len}-byte message while the connection was being set up"
                )));
            }
            if let Some(body) = buf.body(len) {
                buf.consume(len);
                return Ok((tag, body));
            }
        }
        let n = stream
            .read_into(buf)
            .await
            .map_err(|e| Error::io(ErrorKind::Connect, "reading from the server failed", e))?;
        if n == 0 {
            return Err(Error::new(
                ErrorKind::Connect,
                "the server closed the connection while it was being set up",
            ));
        }
    }
}

async fn send(stream: &Stream, out: Vec<u8>) -> Result<(), Error> {
    let (r, _) = stream.write_all(out).await;
    r.map_err(|e| Error::io(ErrorKind::Connect, "writing to the server failed", e))
}

/// A server error while connecting: refused credentials are
/// [`ErrorKind::Auth`], anything else (no such database, too many
/// connections) [`ErrorKind::Connect`].
fn startup_error(config: &Config, body: &[u8]) -> Error {
    match DbError::parse(body) {
        Ok(db) => {
            let kind = if db.code().starts_with("28") {
                ErrorKind::Auth
            } else {
                ErrorKind::Connect
            };
            // PgBouncer's answer to a startup parameter it does not track
            // (its messages are not translated).
            let pooler =
                db.code() == "08P01" && db.message().contains("unsupported startup parameter");
            let message = if pooler && db.message().contains("statement_timeout") {
                format!(
                    "the connection pooler at {} refused the statement_timeout that \
                     giong-postgres sends when connecting. PgBouncer cannot pass it on to the \
                     server (track_extra_parameters accepts it without applying it, and \
                     ignore_startup_parameters drops it): call Config::statement_timeout(None) \
                     and set the limit on the role instead, ALTER ROLE ... SET \
                     statement_timeout = '30s'",
                    config.target()
                )
            } else if pooler {
                format!(
                    "the connection pooler at {} refused a setting given with Config::param: \
                     set it on the role instead (ALTER ROLE ... SET ...)",
                    config.target()
                )
            } else {
                format!("the server at {} refused the connection", config.target())
            };
            Error::with_db(kind, message, db)
        }
        Err(e) => e,
    }
}

/// Refuses an authentication method that [`Config::require_auth`] does not
/// allow, before anything is sent for it.
fn check_auth(config: &Config, method: AuthMethod) -> Result<(), Error> {
    match &config.require_auth {
        Some(allowed) if !allowed.contains(&method) => {
            let allowed: Vec<&str> = allowed.iter().map(|m| m.name()).collect();
            let what = match method {
                AuthMethod::None => "let the client in without authentication".to_owned(),
                m => format!("asked for {} authentication", m.name()),
            };
            Err(Error::new(
                ErrorKind::Auth,
                format!(
                    "the server at {} {what}, but require_auth allows only {}; refusing to go \
                     on, since this is not the server's configured method or not the real \
                     server. Fix pg_hba.conf, or change require_auth",
                    config.target(),
                    allowed.join(", ")
                ),
            ))
        }
        _ => Ok(()),
    }
}

/// The `statement_timeout` to send when connecting, in milliseconds.
fn statement_timeout_ms(config: &Config) -> Result<Option<String>, Error> {
    let Some(timeout) = config.statement_timeout else {
        return Ok(None);
    };
    let ms = timeout.as_micros().div_ceil(1000);
    if ms == 0 {
        return Err(Error::config(
            "Config::statement_timeout(Duration::ZERO) would let no statement run (PostgreSQL \
             reads 0 as no limit, which is not what a zero duration says); give a limit, or \
             Config::statement_timeout(None) to leave it to the server",
        ));
    }
    if ms > i32::MAX as u128 {
        return Err(Error::config(format!(
            "Config::statement_timeout({timeout:?}) is longer than PostgreSQL allows ({} ms, \
             about 24.8 days); give a shorter limit, or Config::statement_timeout(None) to leave \
             it to the server",
            i32::MAX
        )));
    }
    Ok(Some(ms.to_string()))
}

/// The password secret's bytes, if the grants that gave the handle bind it
/// to where `stream` goes.
#[cfg(feature = "unstable-grants")]
fn reveal_password(
    secret: &giong::grant::SecretRef,
    stream: &Stream,
) -> Result<crate::config::Password, Error> {
    secret
        .reveal_to(stream, |bytes| {
            std::str::from_utf8(bytes).map(crate::config::Password::new)
        })
        .map_err(|e| Error::io(ErrorKind::Auth, "the password secret was not revealed", e))?
        .map_err(|_| {
            Error::new(
                ErrorKind::Auth,
                format!("the password secret {:?} is not UTF-8", secret.name()),
            )
        })
}

/// Where the connection goes, for a password secret: a TCP connection made
/// by host name inside a grant, or TLS over one with that name.
#[cfg(feature = "unstable-grants")]
impl giong::grant::Destination for Stream {
    fn peer(&self) -> Option<&giong::grant::Peer> {
        match self {
            Stream::Tcp(tcp) => tcp.peer(),
            #[cfg(feature = "tls")]
            Stream::Tls(tls) => tls.peer(),
            Stream::Unix(_) => None,
        }
    }
}

/// Sends the startup message and authenticates.
pub(crate) async fn startup(stream: Stream, config: &Config) -> Result<Startup, Error> {
    let user = config.user.as_deref().ok_or_else(|| {
        Error::config(
            "no user to log in as; put it in the URL (postgres://USER@host/db) or call Config::user",
        )
    })?;
    let timeout_ms = statement_timeout_ms(config)?;
    let mut params: Vec<(&str, &str)> = vec![("user", user), ("client_encoding", "UTF8")];
    if let Some(ms) = &timeout_ms {
        params.push(("statement_timeout", ms));
    }
    if let Some(db) = &config.dbname {
        params.push(("database", db));
    }
    if let Some(app) = &config.application_name {
        params.push(("application_name", app));
    }
    for (name, value) in &config.params {
        params.push((name, value));
    }
    let mut out = Vec::new();
    protocol::startup(&mut out, &params)?;
    send(&stream, out).await?;

    #[cfg(feature = "tls")]
    let encrypted = matches!(stream, Stream::Tls(_));
    #[cfg(not(feature = "tls"))]
    let encrypted = false;
    let mut buf = ReadBuf::new();
    let mut scram: Option<Scram> = None;
    let mut method = AuthMethod::None;
    #[cfg(feature = "unstable-grants")]
    let revealed = std::cell::OnceCell::new();
    let password = || {
        #[cfg(feature = "unstable-grants")]
        if let (None, Some(secret)) = (&config.password, &config.password_secret) {
            if revealed.get().is_none() {
                let p = reveal_password(secret, &stream)?;
                let _ = revealed.set(p);
            }
            return Ok(&**revealed.get().expect("set above"));
        }
        config.password.as_deref().ok_or_else(|| {
            Error::new(
                ErrorKind::Auth,
                format!(
                    "the server asks for a password for user {user:?}, but none was given; put it \
                     in the URL (postgres://{user}:PASSWORD@host/db) or call Config::password"
                ),
            )
        })
    };
    loop {
        let (tag, range) = next_message(&stream, &mut buf).await?;
        let mut out = Vec::new();
        match parse_backend(tag, buf.bytes(range))? {
            Backend::AuthenticationOk => {
                check_auth(config, method)?;
                break;
            }
            Backend::AuthenticationCleartextPassword => {
                method = AuthMethod::Password;
                check_auth(config, method)?;
                if !encrypted && !config.is_local() {
                    return Err(Error::new(
                        ErrorKind::Auth,
                        format!(
                            "the server at {} asks for the password in clear text over a \
                             connection without TLS; refusing, since anyone on the network could \
                             read it. Turn on TLS (sslmode=verify-full), or use scram-sha-256 in \
                             the server's pg_hba.conf",
                            config.target()
                        ),
                    ));
                }
                // Sized so that nothing moves (and leaves a copy behind)
                // before it is wiped.
                let password = password()?;
                let mut data = Wiped::new(Vec::with_capacity(password.len() + 1));
                data.extend_from_slice(password.as_bytes());
                data.push(0);
                out.reserve_exact(5 + data.len());
                protocol::password(&mut out, &data)?;
            }
            Backend::AuthenticationMd5Password(salt) => {
                method = AuthMethod::Md5;
                check_auth(config, method)?;
                // The salted MD5 answer lets anyone who reads it test
                // password guesses offline at one MD5 each; over the
                // network that takes TLS, or the user's say-so.
                if !encrypted && !config.is_local() && config.require_auth.is_none() {
                    return Err(Error::new(
                        ErrorKind::Auth,
                        format!(
                            "the server at {} asks for an MD5 password over a connection \
                             without TLS; refusing, since anyone on the network could read the \
                             answer and guess the password from it offline. Turn on TLS \
                             (sslmode=verify-full), use scram-sha-256 in the server's \
                             pg_hba.conf, or allow it with require_auth=md5",
                            config.target()
                        ),
                    ));
                }
                let mut data = md5_password(user, password()?, salt).into_bytes();
                data.push(0);
                out.reserve_exact(5 + data.len());
                protocol::password(&mut out, &data)?;
            }
            Backend::AuthenticationSasl(mechanisms) => {
                if !mechanisms.contains(&"SCRAM-SHA-256") {
                    return Err(Error::new(
                        ErrorKind::Auth,
                        format!(
                            "the server offers only the SASL mechanisms {mechanisms:?}; \
                             giong-postgres supports SCRAM-SHA-256"
                        ),
                    ));
                }
                method = AuthMethod::ScramSha256;
                check_auth(config, method)?;
                let s = Scram::new(password()?)?;
                protocol::sasl_initial_response(&mut out, "SCRAM-SHA-256", &s.client_first())?;
                scram = Some(s);
            }
            Backend::AuthenticationSaslContinue(data) => {
                let s = scram.as_mut().ok_or_else(|| {
                    Error::protocol("the server continued a SASL exchange that was never started")
                })?;
                let (salt, iterations) = s.server_first(data)?;
                let salted = Wiped::new(
                    config
                        .scram_keys
                        .salted_password(s.password(), &salt, iterations)
                        .await,
                );
                protocol::password(&mut out, &s.client_final_salted(&salted)?)?;
            }
            Backend::AuthenticationSaslFinal(data) => {
                scram
                    .as_mut()
                    .ok_or_else(|| {
                        Error::protocol(
                            "the server finished a SASL exchange that was never started",
                        )
                    })?
                    .finish(data)?;
            }
            Backend::AuthenticationOther(code) => {
                let method = match code {
                    2 => "Kerberos V5",
                    6 => "SCM credentials",
                    7 | 8 => "GSSAPI",
                    9 => "SSPI",
                    _ => "an unknown method",
                };
                return Err(Error::new(
                    ErrorKind::Auth,
                    format!(
                        "the server asks for {method} authentication (code {code}), which \
                         giong-postgres does not support; use scram-sha-256 in pg_hba.conf"
                    ),
                ));
            }
            Backend::ErrorResponse(body) => return Err(startup_error(config, body)),
            Backend::NoticeResponse | Backend::NegotiateProtocolVersion => {}
            _ => {
                return Err(Error::protocol(format!(
                    "the server sent an unexpected {:?} message during authentication",
                    tag as char
                )))
            }
        }
        if !out.is_empty() {
            // It may hold the password: wiped once written.
            let (r, mut out) = stream.write_all(out).await;
            out.wipe();
            r.map_err(|e| Error::io(ErrorKind::Connect, "writing to the server failed", e))?;
        }
    }
    if scram.as_ref().is_some_and(|s| !s.is_done()) {
        return Err(Error::new(
            ErrorKind::Auth,
            "the server ended SCRAM authentication without proving that it knows the password; \
             refusing to continue",
        ));
    }

    let mut params = Vec::new();
    let mut key = None;
    loop {
        let (tag, range) = next_message(&stream, &mut buf).await?;
        match parse_backend(tag, buf.bytes(range))? {
            Backend::KeyData {
                process_id,
                secret_key,
            } => key = Some((process_id, secret_key)),
            Backend::ParameterStatus { name, value } => {
                params.push((name.to_owned(), value.to_owned()));
            }
            Backend::ReadyForQuery(status) => {
                return Ok(Startup {
                    stream,
                    buf,
                    params,
                    key,
                    status,
                })
            }
            Backend::ErrorResponse(body) => return Err(startup_error(config, body)),
            Backend::NoticeResponse | Backend::NegotiateProtocolVersion => {}
            _ => {
                return Err(Error::protocol(format!(
                    "the server sent an unexpected {:?} message after authentication",
                    tag as char
                )))
            }
        }
    }
}

/// Opens a connection and logs in, within the connect timeout. With
/// fallback hosts or a [`TargetSessionAttrs`] other than `Any`, tries each
/// host in order until one fits. Returns the settings of the host reached,
/// which its cancel requests go to.
pub(crate) async fn connect(config: &Config) -> Result<(Startup, Config), Error> {
    let attrs = config.target_session_attrs;
    if config.fallback.is_empty() && attrs == TargetSessionAttrs::Any {
        return match connect_to(config, attrs).await {
            Ok(startup) => Ok((startup, config.clone())),
            Err(Attempt::Failed(e)) => Err(e),
            Err(Attempt::WrongKind(_)) => unreachable!("any server fits"),
        };
    }
    connect_any(config, attrs).await
}

/// [`connect`] through the list of hosts.
#[cold]
#[inline(never)]
async fn connect_any(
    config: &Config,
    attrs: TargetSessionAttrs,
) -> Result<(Startup, Config), Error> {
    let first = match attrs {
        TargetSessionAttrs::PreferStandby => TargetSessionAttrs::Standby,
        other => other,
    };
    let mut failures = Vec::new();
    let mut not_standby = Vec::new();
    for (host, port) in config.hosts() {
        let one = config.at(host, port);
        match connect_to(&one, first).await {
            Ok(startup) => return Ok((startup, one)),
            Err(Attempt::WrongKind(why)) => {
                failures.push((one.target(), why));
                not_standby.push(one);
            }
            Err(Attempt::Failed(e)) => failures.push((one.target(), Err(e))),
        }
    }
    // No standby: any of the servers that answered will do, in order.
    if attrs == TargetSessionAttrs::PreferStandby {
        for one in not_standby {
            match connect_to(&one, TargetSessionAttrs::Any).await {
                Ok(startup) => return Ok((startup, one)),
                Err(Attempt::Failed(e)) => {
                    let target = one.target();
                    if let Some(f) = failures.iter_mut().find(|f| f.0 == target) {
                        f.1 = Err(e);
                    }
                }
                Err(Attempt::WrongKind(_)) => unreachable!("any server fits"),
            }
        }
    }
    Err(no_host(attrs, failures))
}

/// Why a host was not used.
enum Attempt {
    /// It could not be reached, or refused the login.
    Failed(Error),
    /// It works, but is not the kind of server asked for: why.
    WrongKind(Result<&'static str, Error>),
}

impl From<Error> for Attempt {
    fn from(e: Error) -> Self {
        Attempt::Failed(e)
    }
}

/// The error when no host fits: every host and why it was not used. Of the
/// kind of the hosts' errors when they all have the same one (all refused
/// the password, say), [`ErrorKind::Connect`] otherwise. Where capability
/// grants refused every one, it is a refusal too: trying again changes nothing.
fn no_host(
    attrs: TargetSessionAttrs,
    failures: Vec<(String, Result<&'static str, Error>)>,
) -> Error {
    let what = match attrs {
        TargetSessionAttrs::Any => String::from("no host could be connected to"),
        other => format!(
            "no host is a server for target_session_attrs={}",
            other.name()
        ),
    };
    let refused = |(_, f): &(String, Result<_, Error>)| {
        let e = f.as_ref().err();
        e.is_some_and(|e| giong::grant::is_refusal(e))
    };
    // All were: the last one has its own words, so that it stays the cause.
    let last = match failures.last() {
        Some((host, Err(last))) if failures.iter().all(refused) => Some((host, last)),
        _ => None,
    };
    let shown = last.map(|(_, e)| e.giong_code());
    let reasons: Vec<String> = failures
        .iter()
        .map(|failure| match failure {
            (host, Ok(why)) => format!("{host}: {why}"),
            // With its code, if that is not the one of the error returned.
            (host, Err(e)) if refused(failure) && shown != Some(e.giong_code()) => {
                format!("{host}: {}: {}", e.giong_code(), e.what())
            }
            (host, Err(e)) => format!("{host}: {}", e.what()),
        })
        .collect();
    if let Some((host, last)) = last {
        let others: String = reasons[..reasons.len() - 1]
            .iter()
            .map(|r| format!("{r}; "))
            .collect();
        return last.context(&format!("{what}: {others}{host}"));
    }
    let mut kinds = failures.iter().map(|(_, f)| match f {
        Ok(_) => ErrorKind::Connect,
        Err(e) => e.kind(),
    });
    let first = kinds.next().unwrap_or(ErrorKind::Connect);
    let kind = if kinds.all(|k| k == first) {
        first
    } else {
        ErrorKind::Connect
    };
    Error::new(
        kind,
        format!(
            "{what} ({}); check that the servers are up, or change the hosts or \
             target_session_attrs",
            reasons.join("; ")
        ),
    )
}

/// Opens a connection to the one host of `config` and logs in, within the
/// connect timeout, then checks that the server is the kind `attrs` asks
/// for.
async fn connect_to(config: &Config, attrs: TargetSessionAttrs) -> Result<Startup, Attempt> {
    let limit = config.connect_timeout;
    let attempt = async {
        let mut startup = startup(open(config).await?, config).await?;
        match session_kind(&mut startup, attrs).await {
            Ok(None) => Ok(startup),
            Ok(Some(why)) => Err(Attempt::WrongKind(Ok(why))),
            Err(e) => Err(Attempt::WrongKind(Err(e))),
        }
    };
    match giong::time::timeout(limit, attempt).await {
        Ok(result) => result,
        Err(_) => Err(Attempt::Failed(Error::new(
            ErrorKind::Connect,
            format!(
                "connecting to {} took longer than the connect timeout ({limit:?}); check that \
                 the server is up and reachable, or raise Config::connect_timeout",
                config.target()
            ),
        ))),
    }
}

/// Whether the server of a connection just opened is the kind `attrs` asks
/// for: `None` if it is, or why not. Read from what the server reported
/// (PostgreSQL 14 and later), or asked with one query.
async fn session_kind(
    startup: &mut Startup,
    attrs: TargetSessionAttrs,
) -> Result<Option<&'static str>, Error> {
    let reported = |name: &str| {
        startup
            .params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v == "on")
    };
    let hot_standby = reported("in_hot_standby");
    let read_only_default = reported("default_transaction_read_only");
    Ok(match attrs {
        TargetSessionAttrs::Any => None,
        TargetSessionAttrs::ReadWrite | TargetSessionAttrs::ReadOnly => {
            let read_only = match (hot_standby, read_only_default) {
                (Some(standby), Some(read_only)) => standby || read_only,
                _ => ask(startup, "SHOW transaction_read_only").await? == "on",
            };
            match (attrs, read_only) {
                (TargetSessionAttrs::ReadWrite, true) => {
                    Some("its sessions are read-only (a standby, or default_transaction_read_only)")
                }
                (TargetSessionAttrs::ReadOnly, false) => Some("its sessions can write"),
                _ => None,
            }
        }
        _ => {
            let standby = match hot_standby {
                Some(standby) => standby,
                None => ask(startup, "SELECT pg_catalog.pg_is_in_recovery()").await? == "t",
            };
            match (attrs, standby) {
                (TargetSessionAttrs::Primary, true) => Some("it is a standby"),
                (TargetSessionAttrs::Standby | TargetSessionAttrs::PreferStandby, false) => {
                    Some("it is not a standby")
                }
                _ => None,
            }
        }
    })
}

/// Runs `sql`, one statement returning one row of one column, on a
/// connection just opened, and returns the value as text.
async fn ask(startup: &mut Startup, sql: &str) -> Result<String, Error> {
    let mut out = Vec::new();
    protocol::query(&mut out, sql)?;
    send(&startup.stream, out).await?;
    let mut value = None;
    let mut error = None;
    loop {
        let (tag, range) = next_message(&startup.stream, &mut startup.buf).await?;
        let body = startup.buf.bytes(range);
        match parse_backend(tag, body)? {
            Backend::DataRow(row) => {
                let mut first = None;
                protocol::data_row(row, 1, |v| first = v)?;
                value = first.and_then(|r| std::str::from_utf8(&row[r]).ok().map(str::to_owned));
            }
            Backend::ErrorResponse(fields) => {
                error = Some(Error::from_db(DbError::parse(fields)?, None));
            }
            Backend::ParameterStatus { name, value } => {
                match startup.params.iter_mut().find(|(n, _)| n == name) {
                    Some(entry) => entry.1 = value.to_owned(),
                    None => startup.params.push((name.to_owned(), value.to_owned())),
                }
            }
            Backend::ReadyForQuery(status) => {
                startup.status = status;
                break;
            }
            Backend::RowDescription(_)
            | Backend::CommandComplete(_)
            | Backend::NoticeResponse
            | Backend::NotificationResponse => {}
            _ => {
                return Err(Error::protocol(format!(
                    "the server sent an unexpected {:?} message to {sql:?}",
                    tag as char
                )))
            }
        }
    }
    match (error, value) {
        (Some(e), _) => Err(e),
        (None, Some(v)) => Ok(v),
        (None, None) => Err(Error::protocol(format!(
            "the server sent no value for {sql:?}"
        ))),
    }
}

/// Asks the server to cancel what the connection with this key is running.
pub(crate) async fn cancel(config: &Config, key: (i32, i32)) -> Result<(), Error> {
    let attempt = async {
        let stream = open(config).await?;
        let mut out = Vec::with_capacity(16);
        protocol::cancel_request(&mut out, key.0, key.1);
        send(&stream, out).await?;
        // The server closes the connection once it has read the request.
        loop {
            match stream.recv().await {
                Ok(chunk) if !chunk.is_empty() => continue,
                _ => return Ok(()),
            }
        }
    };
    let limit = config.connect_timeout;
    giong::time::timeout(limit, attempt)
        .await
        .unwrap_or_else(|_| {
            Err(Error::new(
                ErrorKind::Connect,
                format!(
                "sending the cancel request to {} took longer than the connect timeout ({limit:?})",
                config.target()
            ),
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed_message(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut m = vec![tag];
        m.extend_from_slice(&(body.len() as i32 + 4).to_be_bytes());
        m.extend_from_slice(body);
        m
    }

    /// What a server answers to a query of one text value.
    fn one_value(value: &str) -> Vec<u8> {
        let mut columns = 1i16.to_be_bytes().to_vec();
        columns.extend_from_slice(b"v\0");
        columns.extend_from_slice(&0i32.to_be_bytes());
        columns.extend_from_slice(&0i16.to_be_bytes());
        columns.extend_from_slice(&25i32.to_be_bytes());
        columns.extend_from_slice(&(-1i16).to_be_bytes());
        columns.extend_from_slice(&(-1i32).to_be_bytes());
        columns.extend_from_slice(&0i16.to_be_bytes());
        let mut row = 1i16.to_be_bytes().to_vec();
        row.extend_from_slice(&(value.len() as i32).to_be_bytes());
        row.extend_from_slice(value.as_bytes());
        [
            framed_message(b'T', &columns),
            framed_message(b'D', &row),
            framed_message(b'C', b"SELECT 1\0"),
            framed_message(b'Z', b"I"),
        ]
        .concat()
    }

    #[test]
    fn a_server_before_postgresql_14_is_asked_what_it_is() {
        use TargetSessionAttrs::*;
        giong::block_on(async {
            for (attrs, answer, fits) in [
                (ReadWrite, "on", false),
                (ReadWrite, "off", true),
                (ReadOnly, "on", true),
                (Standby, "t", true),
                (Primary, "t", false),
                (PreferStandby, "f", false),
            ] {
                let (ours, theirs) = UnixStream::pair().unwrap();
                let reply = one_value(answer);
                let server = giong::spawn(async move {
                    let query = theirs.recv().await.unwrap();
                    assert_eq!(query.first(), Some(&b'Q'));
                    theirs.write_all(reply).await.0.unwrap();
                });
                let mut startup = Startup {
                    stream: Stream::Unix(ours),
                    buf: ReadBuf::new(),
                    params: vec![("server_version".into(), "13.9".into())],
                    key: None,
                    status: b'I',
                };
                let kind = session_kind(&mut startup, attrs).await.unwrap();
                assert_eq!(kind.is_none(), fits, "{attrs:?} {answer}");
                server.await.unwrap();
            }
            // A server of PostgreSQL 14 or later says, and is not asked.
            let (ours, _theirs) = UnixStream::pair().unwrap();
            let mut startup = Startup {
                stream: Stream::Unix(ours),
                buf: ReadBuf::new(),
                params: vec![
                    ("in_hot_standby".into(), "on".into()),
                    ("default_transaction_read_only".into(), "off".into()),
                ],
                key: None,
                status: b'I',
            };
            assert!(session_kind(&mut startup, ReadWrite)
                .await
                .unwrap()
                .is_some());
            assert!(session_kind(&mut startup, Standby).await.unwrap().is_none());
        });
    }

    /// Feeds `chunk` the way a receive into lent storage does: the kernel
    /// writes up to the room it is given, so a chunk may take several.
    fn feed_lent(buf: &mut ReadBuf, mut chunk: &[u8], room: usize) {
        use giong::IoBufMut;
        while !chunk.is_empty() {
            let mut tail = buf.lend(room);
            assert!(tail.capacity() >= room);
            let n = chunk.len().min(tail.capacity());
            // SAFETY: `n` fits in the room lent, and the bytes are written
            // before they are marked.
            unsafe {
                std::ptr::copy_nonoverlapping(chunk.as_ptr(), tail.as_mut_ptr(), n);
                tail.set_init(n);
            }
            assert_eq!(giong::IoBuf::len(&tail), n);
            buf.filled(tail);
            chunk = &chunk[n..];
        }
    }

    /// A message of `len` bytes in all, tagged `tag`, filled with `fill`.
    fn message(tag: u8, len: usize, fill: u8) -> Vec<u8> {
        let mut out = vec![tag];
        out.extend_from_slice(&(len as u32 - 1).to_be_bytes());
        out.resize(len, fill);
        out
    }

    #[test]
    fn a_receive_into_lent_storage_reads_what_copying_reads() {
        let mut input = message(b'D', 20, 1);
        input.extend(message(b'D', 3 << 20, 2));
        input.extend(message(b'C', 13, 3));
        for room in [1, 5, 4096, 64 * 1024] {
            for lent in [false, true] {
                let mut buf = ReadBuf::new();
                let mut seen = Vec::new();
                for chunk in input.chunks(room.max(1000)) {
                    if lent {
                        feed_lent(&mut buf, chunk, room);
                    } else {
                        buf.extend(chunk);
                    }
                    while let Some((tag, len)) = buf.peek().unwrap() {
                        if len > 1 << 20 {
                            // Thrown away as it lands, like an oversized row.
                            buf.skip(len);
                            seen.push((tag, len, None));
                            continue;
                        }
                        let Some(body) = buf.body(len) else { break };
                        seen.push((tag, len, Some(buf.bytes(body).to_vec())));
                        buf.consume(len);
                    }
                    assert!(
                        buf.data.len() < 1 << 20,
                        "room {room}: the big message was kept"
                    );
                }
                assert_eq!(
                    seen,
                    [
                        (b'D', 20, Some(vec![1; 15])),
                        (b'D', 3 << 20, None),
                        (b'C', 13, Some(vec![3; 8])),
                    ],
                    "room {room}, lent {lent}"
                );
            }
        }
    }
}
