//! Opening a connection: the socket, TLS, and the RESP3 handshake.

use std::io;
use std::net::Shutdown;
use std::ops::Deref;
use std::time::Duration;

use crate::secret::Wipe;
use giong::net::{Keepalive, TcpStream, UnixStream};
use giong::RecvBuf;
#[cfg(feature = "tls")]
use giong_tls::TlsStream;

use crate::cmd::{cmd, Cmd};
use crate::config::{Config, Host};
use crate::error::{Error, ErrorKind, ServerError};
use crate::resp::{Next, ReadBuf};
use crate::value::Value;

/// A dead peer is noticed after about a minute: keepalive probes start after
/// 30 s of silence and give up after three more 10 s apart, and data the
/// server has not acknowledged for 60 s fails the connection.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const KEEPALIVE_RETRIES: u32 = 3;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const USER_TIMEOUT: Duration = Duration::from_secs(60);

/// The largest reply accepted during the handshake.
const SETUP_LIMIT: usize = 1 << 20;

/// Free room asked of the read buffer before each receive: replies that
/// arrive together are taken in one receive up to this much.
const READ_ROOM: usize = 64 * 1024;

/// The socket under a connection.
pub(crate) enum Stream {
    Tcp(TcpStream),
    Unix(UnixStream),
    #[cfg(feature = "tls")]
    Tls(Box<TlsStream>),
    /// No socket: for driving a connection's reply matching from the fuzz
    /// target and the tests, without a runtime.
    #[cfg(any(test, fuzzing))]
    Detached,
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
            #[cfg(any(test, fuzzing))]
            Stream::Detached => std::future::pending().await,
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
            #[cfg(any(feature = "tls", test, fuzzing))]
            _ => {
                let chunk = self.recv().await?;
                buf.extend(&chunk);
                return Ok(chunk.len());
            }
        };
        let (result, tail) = match self {
            Stream::Tcp(s) => s.read(tail).await,
            Stream::Unix(s) => s.read(tail).await,
            #[cfg(any(feature = "tls", test, fuzzing))]
            _ => unreachable!("only sockets read in place"),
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
            #[cfg(any(test, fuzzing))]
            Stream::Detached => (Ok(()), buf),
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
            #[cfg(any(test, fuzzing))]
            Stream::Detached => Ok(()),
        };
    }

    /// Gives back what a TLS connection can build again on its next record
    /// (its expanded record keys, about 1.1 KiB): the pool's connection has
    /// been idle a while. Nothing for other sockets.
    pub(crate) fn idle(&self) {
        #[cfg(feature = "tls")]
        if let Stream::Tls(s) = self {
            s.idle();
        }
    }
}

/// What the server said while the connection was being set up.
pub(crate) struct Startup {
    pub stream: Stream,
    pub buf: ReadBuf,
    pub server: Server,
    /// Where the connection went when that is not the configuration's own
    /// host: the primary that the sentinels named.
    pub at: Option<Config>,
}

/// What `HELLO` told about the server.
#[derive(Clone, Debug, Default)]
pub(crate) struct Server {
    /// `redis` or `valkey`.
    pub name: String,
    pub version: String,
    pub id: i64,
    /// `standalone`, `sentinel` or `cluster`.
    pub mode: String,
}

pub(crate) fn connect_error(
    config: &Config,
    message: impl std::fmt::Display,
    e: io::Error,
) -> Error {
    let target = config.target();
    // A capability grant that refused it says what to do.
    let message = match giong::grant::is_refusal(&e) {
        true => format!("cannot connect to {target}"),
        false => format!("cannot connect to {target}: {message}"),
    };
    Error::io(ErrorKind::Connect, message, e)
}

/// Turns off Nagle's algorithm (commands are written whole) and sets up
/// keepalive, so that a server that vanished is noticed.
fn tune(tcp: &TcpStream) -> io::Result<()> {
    tcp.set_nodelay(true)?;
    tcp.set_keepalive(Some(Keepalive {
        idle: KEEPALIVE_IDLE,
        interval: KEEPALIVE_INTERVAL,
        retries: KEEPALIVE_RETRIES,
    }))?;
    // Only Linux has TCP_USER_TIMEOUT; elsewhere the keepalive probes alone
    // notice a vanished server.
    #[cfg(target_os = "linux")]
    tcp.set_user_timeout(Some(USER_TIMEOUT))?;
    Ok(())
}

/// Opens a connection and logs in, within the connect timeout. With
/// sentinels, to the primary they name.
pub(crate) async fn connect(config: &Config) -> Result<Startup, Error> {
    #[cfg(feature = "sentinel")]
    if let Some(sentinels) = &config.sentinel {
        return crate::sentinel::connect(config, sentinels).await;
    }
    match giong::time::timeout(config.connect_timeout, open(config)).await {
        Ok(result) => result,
        Err(_) => Err(Error::new(
            ErrorKind::Connect,
            format!(
                "cannot connect to {}: no answer within the connect timeout of {:?} (raise it \
                 with Config::connect_timeout, or check that the server is reachable)",
                config.target(),
                config.connect_timeout
            ),
        )),
    }
}

pub(crate) async fn open(config: &Config) -> Result<Startup, Error> {
    let stream = open_stream(config).await?;
    handshake(config, stream).await
}

/// The socket, and TLS over it, without logging in.
pub(crate) async fn open_stream(config: &Config) -> Result<Stream, Error> {
    Ok(match &config.host {
        Host::Unix(path) => {
            let stream = UnixStream::connect(path).await.map_err(|e| {
                connect_error(
                    config,
                    "is the server running, and is this its socket (its `unixsocket` setting)?",
                    e,
                )
            })?;
            Stream::Unix(stream)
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
            let stream = Stream::Tcp(tcp);
            #[cfg(feature = "tls")]
            let stream = match tls {
                None => Stream::Tcp(tcp),
                Some(connector) => {
                    let tls = connector.connect(host, tcp).await.map_err(|e| {
                        connect_error(
                            config,
                            "the TLS handshake failed (does the server listen for TLS on this \
                             port, its `tls-port`?)",
                            e,
                        )
                    })?;
                    Stream::Tls(Box::new(tls))
                }
            };
            stream
        }
    })
}

/// The bytes of `HELLO 3` (with the credentials and the client name) and
/// `SELECT`. The password is in them: each buffer it goes through is sized
/// so that it never moves (which would leave a copy behind), the command's
/// own is wiped here, and the caller wipes the one returned once written.
pub(crate) fn hello(config: &Config, password: Option<&str>) -> Result<Vec<u8>, Error> {
    // Checked before the password is in a buffer that would then need wiping.
    if let Some(name) = &config.client_name {
        if name.is_empty() || name.bytes().any(|b| b <= b' ' || b > b'~') {
            return Err(Error::config(format!(
                "the client name {name:?} must be printable ASCII without spaces"
            )));
        }
    }
    if config.user.is_some() && password.is_none() {
        return Err(Error::config(
            "a user name was given without a password; Redis logs in with both",
        ));
    }
    let user = config.user.as_deref().unwrap_or("default");
    let name_len = config.client_name.as_ref().map_or(0, String::len);
    let password_len = password.map_or(0, str::len);
    // 256 is more than the fixed arguments and the framing of all seven take.
    let room = 256 + user.len() + password_len + name_len;
    let mut hello = Cmd::with_capacity("HELLO", room).arg(3);
    if let Some(password) = password {
        hello = hello.arg("AUTH").arg(user).arg(password);
    }
    if let Some(name) = &config.client_name {
        hello = hello.arg("SETNAME").arg(name.as_str());
    }
    debug_assert_eq!(
        hello.capacity(),
        room,
        "the HELLO command outgrew its buffer"
    );
    let select: Option<Cmd> = (config.database != 0).then(|| cmd("SELECT").arg(config.database));
    let len = hello.encoded_len() + select.as_ref().map_or(0, Cmd::encoded_len);
    let mut out = Vec::with_capacity(len);
    hello.encode(&mut out);
    hello.wipe();
    if let Some(s) = &select {
        s.encode(&mut out);
    }
    debug_assert_eq!(out.capacity(), len, "HELLO and SELECT outgrew their buffer");
    Ok(out)
}

/// The password secret's bytes, if the grants that gave the handle bind it
/// to where `stream` goes.
#[cfg(feature = "unstable-grants")]
fn reveal_password(
    secret: &giong::grant::SecretRef,
    stream: &Stream,
) -> Result<crate::secret::Wiped<String>, Error> {
    secret
        .reveal_to(stream, |bytes| {
            std::str::from_utf8(bytes).map(|p| crate::secret::Wiped::new(p.to_owned()))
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
            _ => None,
        }
    }
}

/// `HELLO 3` with the credentials and the client name, then `SELECT`, sent
/// together.
async fn handshake(config: &Config, stream: Stream) -> Result<Startup, Error> {
    #[cfg(feature = "unstable-grants")]
    let revealed = match (&config.password, &config.password_secret) {
        (None, Some(secret)) => Some(reveal_password(secret, &stream)?),
        _ => None,
    };
    #[cfg(feature = "unstable-grants")]
    let password = revealed
        .as_ref()
        .map(|p| p.as_str())
        .or(config.password.as_deref());
    #[cfg(not(feature = "unstable-grants"))]
    let password = config.password.as_deref();
    let out = hello(config, password)?;
    let (written, mut out) = stream.write_all(out).await;
    // It holds the password.
    out.wipe();
    written.map_err(|e| connect_error(config, "writing to the server failed", e))?;

    let mut buf = ReadBuf::new();
    let reply = read(config, &stream, &mut buf).await?;
    let server = match reply {
        Value::Map(fields) => server_info(fields),
        Value::Error(e) => {
            // The SELECT after it was refused too (not logged in); read it
            // so the message is about the first error only.
            return Err(hello_error(config, e));
        }
        other => {
            return Err(Error::protocol(format!(
                "the server answered HELLO with {}",
                other.describe()
            )))
        }
    };
    if config.database != 0 {
        match read(config, &stream, &mut buf).await? {
            Value::Status(_) => {}
            Value::Error(e) => {
                return Err(Error::with_server(
                    ErrorKind::Connect,
                    format!(
                        "the server at {} refused database {} (it has `databases` of them, 16 \
                         unless set otherwise; a cluster has only database 0)",
                        config.target(),
                        config.database
                    ),
                    e,
                ))
            }
            other => {
                return Err(Error::protocol(format!(
                    "the server answered SELECT with {}",
                    other.describe()
                )))
            }
        }
    }
    Ok(Startup {
        stream,
        buf,
        server,
        at: None,
    })
}

/// Reads one reply during the handshake.
pub(crate) async fn read(
    config: &Config,
    stream: &Stream,
    buf: &mut ReadBuf,
) -> Result<Value, Error> {
    loop {
        match buf.next(SETUP_LIMIT)? {
            Next::Ready(n) => {
                if buf.is_push() {
                    buf.skip(n);
                    continue;
                }
                return buf.take(n);
            }
            // A push message nobody waits for: passed over.
            Next::TooLarge { push: true } => continue,
            Next::TooLarge { push: false } => {
                return Err(Error::protocol(
                    "the server sent a reply of more than 1 MiB to the handshake",
                ))
            }
            Next::Pending => {}
        }
        let n = stream
            .read_into(buf)
            .await
            .map_err(|e| connect_error(config, "reading from the server failed", e))?;
        if n == 0 {
            return Err(Error::new(
                ErrorKind::Connect,
                format!(
                    "cannot connect to {}: the server closed the connection during the \
                     handshake (too many clients, or protected mode refusing a remote client \
                     without a password?)",
                    config.target()
                ),
            ));
        }
    }
}

/// Turns the server's refusal of `HELLO` into an error that says what to do.
pub(crate) fn hello_error(config: &Config, e: ServerError) -> Error {
    let target = config.target();
    match e.code() {
        "WRONGPASS" => Error::with_server(
            ErrorKind::Auth,
            format!("the server at {target} refused the user name or password"),
            e,
        ),
        "NOAUTH" => Error::with_server(
            ErrorKind::Auth,
            format!(
                "the server at {target} needs a password: set Config::password, or \
                 :password@ in the URL"
            ),
            e,
        ),
        "NOPERM" => Error::with_server(
            ErrorKind::Auth,
            format!("the user may not run HELLO on the server at {target}"),
            e,
        ),
        "NOPROTO" => Error::with_server(
            ErrorKind::Connect,
            format!("the server at {target} does not speak RESP3, which giong-redis needs"),
            e,
        ),
        _ if e.message().contains("unknown command") => Error::with_server(
            ErrorKind::Connect,
            format!(
                "the server at {target} does not know HELLO: giong-redis needs Redis 6 or \
                 later, or Valkey"
            ),
            e,
        ),
        _ => Error::with_server(
            ErrorKind::Connect,
            format!("the server at {target} refused the handshake"),
            e,
        ),
    }
}

pub(crate) fn server_info(fields: Vec<(Value, Value)>) -> Server {
    let mut server = Server::default();
    for (k, v) in fields {
        let text = || v.as_str().unwrap_or_default().to_owned();
        match k.as_str() {
            Some("server") => server.name = text(),
            Some("version") => server.version = text(),
            Some("mode") => server.mode = text(),
            Some("id") => server.id = v.as_int().unwrap_or(0),
            _ => {}
        }
    }
    server
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hello_holding_the_password_never_moves_in_memory() {
        // The debug assertions in `hello` fail if a buffer grew (and left a
        // copy of the password behind): the longest arguments, a database.
        for (user, password, name) in [
            ("u", "p", "n"),
            ("a-user", "secret", "app"),
            (&*"u".repeat(300), &*"p".repeat(70_000), &*"n".repeat(500)),
        ] {
            let config = Config::new()
                .user(user)
                .password(password)
                .client_name(name)
                .database(15);
            let out = hello(&config, config.password.as_deref()).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(text.starts_with("*7\r\n$5\r\nHELLO\r\n$1\r\n3\r\n$4\r\nAUTH\r\n"));
            assert!(text.contains(password) && text.ends_with("$6\r\nSELECT\r\n$2\r\n15\r\n"));
        }
        let out = hello(&Config::new(), None).unwrap();
        assert_eq!(out, b"*2\r\n$5\r\nHELLO\r\n$1\r\n3\r\n");
        assert!(hello(&Config::new().user("u"), None).is_err());
        assert!(hello(&Config::new().password("p").client_name("a b"), Some("p")).is_err());
    }
}
