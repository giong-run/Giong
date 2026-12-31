//! Where to connect and how.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
#[cfg(feature = "sentinel")]
use std::sync::Arc;
use std::time::Duration;

use crate::secret::Wiped;
#[cfg(feature = "tls")]
use giong_tls::TlsConnector;

use crate::error::Error;
#[cfg(feature = "tls")]
use crate::error::ErrorKind;

/// How the connection is encrypted.
///
/// Non-exhaustive, so that other ways to check a server (pinning a
/// certificate, say) can be added without breaking a `match`.
///
/// `Verify` needs the `tls` feature (on by default); without it, `Disable`
/// is the only variant.
#[derive(Clone)]
#[non_exhaustive]
pub enum Tls {
    /// No TLS. Use it only on a network you trust: anyone on the path can
    /// read and change what is sent, the password included.
    ///
    /// Without TLS set either way, giong-redis refuses to send a password
    /// to anything but this machine in clear text; choosing `Disable` (or
    /// `?tls=disable` in a `redis://` URL) is how to send it anyway.
    Disable,
    /// TLS, checking the server's certificate with this connector: against
    /// its trusted authorities, and against the host name the client
    /// connects to.
    #[cfg(feature = "tls")]
    Verify(TlsConnector),
}

impl fmt::Debug for Tls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Tls::Disable => f.write_str("Disable"),
            #[cfg(feature = "tls")]
            Tls::Verify(_) => f.write_str("Verify(..)"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Host {
    /// A DNS name or an IP address.
    Tcp(String),
    /// The path of the server's Unix socket.
    Unix(PathBuf),
}

/// A password, wiped from memory when dropped (and so in each clone of a
/// [`Config`] as it goes).
#[derive(Clone)]
pub(crate) struct Password(Wiped<String>);

impl std::ops::Deref for Password {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

/// Connection settings: where the server is, who to log in as, and the
/// limits that apply to the connection.
///
/// Build one with [`Config::from_url`] or with the setters:
///
/// ```
/// use std::time::Duration;
/// use giong_redis::Config;
///
/// # #[cfg(feature = "tls")] // rediss:// needs it
/// let config = Config::from_url("rediss://app:secret@cache.internal:6380/2")?;
///
/// let same_place = Config::new()
///     .host("cache.internal")
///     .port(6380)
///     .user("app")
///     .password("secret")
///     .database(2)
///     .response_timeout(Duration::from_millis(500));
/// # Ok::<_, giong_redis::Error>(())
/// ```
///
/// Every limit has a finite default, documented on its setter: a command
/// never waits forever for its reply, and a reply never takes more memory
/// than [`max_reply_size`](Self::max_reply_size).
///
/// **TLS** is used when the URL starts with `rediss://`, or when
/// [`tls`](Self::tls) asks for it: the server's certificate is checked
/// against the certificate authorities installed on the machine (or those
/// given), and against the host name. `redis://` and a Unix socket do not
/// use TLS. TLS needs the `tls` feature (on by default): without it, a
/// `rediss://` URL fails with [`ErrorKind::Config`](crate::ErrorKind)
/// (`GIONG-E3201`), which names the feature.
///
/// **A password is not sent in clear text to another machine**: with a
/// password, a `redis://` connection to anything but a loopback address
/// (or a Unix socket) fails with [`ErrorKind::Config`](crate::ErrorKind),
/// since anyone on the path could read the `AUTH`. Use `rediss://`, or say
/// that the network is trusted with [`Tls::Disable`] (`?tls=disable` in the
/// URL).
#[derive(Clone)]
pub struct Config {
    pub(crate) host: Host,
    pub(crate) port: u16,
    pub(crate) user: Option<String>,
    pub(crate) password: Option<Password>,
    /// The password as a capability grant's secret, revealed only to a
    /// server it is bound to (`password_secret`).
    #[cfg(feature = "unstable-grants")]
    pub(crate) password_secret: Option<giong::grant::SecretRef>,
    pub(crate) database: u32,
    pub(crate) client_name: Option<String>,
    tls: Option<Tls>,
    pub(crate) connect_timeout: Duration,
    pub(crate) response_timeout: Duration,
    pub(crate) max_reply_size: usize,
    /// The sentinels to ask where the primary is, instead of `host`.
    #[cfg(feature = "sentinel")]
    pub(crate) sentinel: Option<Arc<crate::sentinel::Sentinels>>,
    /// The password the sentinels ask for, if any.
    #[cfg(feature = "sentinel")]
    pub(crate) sentinel_password: Option<Password>,
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether `host` names a Unix socket rather than a server on the network:
/// an absolute path, which on Windows may also start with a drive letter
/// (`C:\run\...`), as Windows' own Unix sockets are named.
fn is_socket_path(host: &str) -> bool {
    host.starts_with('/') || (cfg!(windows) && std::path::Path::new(host).is_absolute())
}

impl Config {
    /// The server and database, without user or password, for diagnostics:
    /// `cache.internal:6379/0`.
    pub(crate) fn describe(&self) -> String {
        #[cfg(feature = "sentinel")]
        if let Some(s) = &self.sentinel {
            return format!("{}/{}", s.describe(), self.database);
        }
        let server = match &self.host {
            Host::Tcp(host) if host.contains(':') => format!("[{host}]:{}", self.port),
            Host::Tcp(host) => format!("{host}:{}", self.port),
            Host::Unix(path) => path.display().to_string(),
        };
        format!("{server}/{}", self.database)
    }

    /// Settings for `localhost:6379`, database 0, no password, and the
    /// default limits.
    pub fn new() -> Self {
        Self {
            host: Host::Tcp("localhost".to_owned()),
            port: 6379,
            user: None,
            password: None,
            #[cfg(feature = "unstable-grants")]
            password_secret: None,
            database: 0,
            client_name: None,
            tls: None,
            connect_timeout: Duration::from_secs(10),
            response_timeout: Duration::from_secs(30),
            max_reply_size: 64 << 20,
            #[cfg(feature = "sentinel")]
            sentinel: None,
            #[cfg(feature = "sentinel")]
            sentinel_password: None,
        }
    }

    /// The server's host: a DNS name, an IP address, or the absolute path
    /// of its Unix socket (such as `/run/redis/redis.sock`, or on Windows
    /// `C:\redis\redis.sock`).
    pub fn host(mut self, host: &str) -> Self {
        self.host = if is_socket_path(host) {
            Host::Unix(PathBuf::from(host))
        } else {
            let host = host
                .strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .unwrap_or(host);
            Host::Tcp(host.to_owned())
        };
        self
    }

    /// The server's port, 6379 by default.
    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// The user to log in as, for servers with ACL users (Redis 6 and
    /// later). Without one, the password is the `default` user's.
    pub fn user(mut self, user: &str) -> Self {
        self.user = Some(user.to_owned());
        self
    }

    /// The password, if the server asks for one (`requirepass`, or the ACL
    /// user's).
    ///
    /// The copy kept here, and every copy made while logging in, is wiped
    /// from memory when dropped; the string passed in is the caller's.
    pub fn password(mut self, password: &str) -> Self {
        self.password = Some(Password(Wiped::new(password.to_owned())));
        self
    }

    /// The password as a capability grant's secret (see
    /// [`giong::grant::secret`]): it is revealed only if every grant that
    /// gave the handle binds the secret to the server's host and port, and
    /// the connection was made to that host by name (over TLS, with that
    /// name as the server's); otherwise connecting fails with `GIONG-E0054`.
    /// A password set with [`password`](Self::password) is used first.
    #[cfg(feature = "unstable-grants")]
    pub fn password_secret(mut self, secret: giong::grant::SecretRef) -> Self {
        self.password_secret = Some(secret);
        self
    }

    /// The database to use, 0 by default. Every connection selects it when
    /// it opens; `SELECT` cannot change it later.
    pub fn database(mut self, database: u32) -> Self {
        self.database = database;
        self
    }

    /// The name the server shows for the connection in `CLIENT LIST`.
    pub fn client_name(mut self, name: &str) -> Self {
        self.client_name = Some(name.to_owned());
        self
    }

    /// Whether and how to use TLS (see [the type's documentation](Self) for
    /// what happens when this is not set).
    pub fn tls(mut self, tls: Tls) -> Self {
        self.tls = Some(tls);
        self
    }

    /// The longest that opening a connection may take, from name resolution
    /// to the end of the handshake: 10 seconds by default.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// The longest a command waits for its reply: 30 seconds by default.
    /// Past it the command fails with
    /// [`ErrorKind::Timeout`](crate::ErrorKind::Timeout), though it may
    /// still run on the server, and the connection stays usable.
    ///
    /// Redis answers most commands in microseconds, so this is a safety
    /// net; set it near what the caller can wait (such as 500 ms for a
    /// cache). Blocking commands sent with
    /// [`Client::query_blocking`](crate::Client::query_blocking) are not
    /// bound by it: their own timeout argument bounds them.
    pub fn response_timeout(mut self, timeout: Duration) -> Self {
        self.response_timeout = timeout;
        self
    }

    /// The largest reply one command may return: 64 MiB by default, counted
    /// as the memory it takes once read, which is its bytes and 48 more for
    /// each element (each becomes a [`Value`](crate::Value)). A larger reply
    /// fails with [`ErrorKind::TooLarge`](crate::ErrorKind::TooLarge); it
    /// is read and thrown away as it arrives, and the connection stays
    /// usable.
    ///
    /// A reply of many small elements counts for much more than its bytes:
    /// `LRANGE` of a million 10-byte members is 17 MB as sent, and counts
    /// for 65 MB. Bytes alone, an array of 20 million nulls (57 MiB as
    /// sent) took 960 MB.
    pub fn max_reply_size(mut self, bytes: usize) -> Self {
        self.max_reply_size = bytes;
        self
    }

    /// Finds the server through Redis Sentinel: every connection opened
    /// with this configuration (by [`Client::connect`](crate::Client::connect),
    /// a [`Pool`](crate::Pool) or [`PubSub::connect`](crate::PubSub::connect))
    /// first asks the sentinels where the primary named `master` is, then
    /// connects to it and checks that it is a primary (`ROLE`). So after a
    /// failover each new connection goes to the new primary, and a
    /// [`Pool`](crate::Pool) leaves its connections to the old one as soon
    /// as a sentinel announces the failover. A [`Client`](crate::Client)
    /// stays connected to the server it opened: after a failover its
    /// commands fail (the old primary closes its clients, or answers
    /// `READONLY`), and a new one reaches the new primary.
    ///
    /// Each sentinel is `host:port`, `host` (port 26379) or `[ipv6]:port`,
    /// asked in turn, starting with the one that answered last. The host
    /// and port set otherwise are not used; the user, password, database,
    /// TLS and limits are the primary's. The sentinels are reached with the
    /// same TLS (checked against each sentinel's host name) and logged in
    /// to with [`sentinel_password`](Self::sentinel_password) only.
    ///
    /// The whole search, the primary's handshake included, takes at most
    /// [`connect_timeout`](Self::connect_timeout); a sentinel that does not
    /// answer is given its share of it before the next is asked. While a
    /// failover is under way (the address given is not a primary yet, or
    /// does not answer), the search is tried again until the timeout.
    /// Connecting fails with [`ErrorKind::Connect`](crate::ErrorKind) when
    /// no primary is found, saying what each sentinel answered, and with
    /// [`ErrorKind::Config`](crate::ErrorKind) when a sentinel's address
    /// cannot be read.
    ///
    /// **The sentinels are believed**, and they believe what is published on
    /// the primary's `__sentinel__:hello` channel: whoever may publish there
    /// can name another server as the primary, to every client, which then
    /// logs in to it with the password. Before code that is not trusted gets
    /// a connection or a pool, leave that channel out of the user's ACL (a
    /// user made with `resetchannels` has none but those given to it).
    ///
    /// ```
    /// use giong_redis::Config;
    ///
    /// # #[cfg(feature = "tls")] // rediss:// needs it
    /// let config = Config::from_url("rediss://app:secret@cache")?
    ///     .sentinels("mymaster", &["10.0.0.1:26379", "10.0.0.2:26379", "10.0.0.3"]);
    /// // The same, as a URL:
    /// # #[cfg(feature = "tls")]
    /// let same = Config::from_url(
    ///     "rediss+sentinel://app:secret@10.0.0.1:26379,10.0.0.2:26379,10.0.0.3/mymaster",
    /// )?;
    /// # Ok::<_, giong_redis::Error>(())
    /// ```
    #[cfg(feature = "sentinel")]
    pub fn sentinels(mut self, master: &str, sentinels: &[&str]) -> Self {
        self.sentinel = Some(Arc::new(crate::sentinel::Sentinels::new(
            master,
            sentinels.iter().map(|s| (*s).to_owned()).collect(),
        )));
        self
    }

    /// The password the sentinels ask for (their `requirepass`), sent as
    /// the `default` user's. Without one, the sentinels are asked without
    /// logging in: the primary's password is never sent to them.
    ///
    /// As with the primary's, it is not sent in clear text to another
    /// machine unless [`Tls::Disable`] says the network is trusted, and it
    /// is wiped from memory when dropped.
    #[cfg(feature = "sentinel")]
    pub fn sentinel_password(mut self, password: &str) -> Self {
        self.sentinel_password = Some(Password(Wiped::new(password.to_owned())));
        self
    }

    /// The settings for one sentinel: its host and port, its password and
    /// no user or database; TLS and limits as for the primary.
    #[cfg(feature = "sentinel")]
    pub(crate) fn for_sentinel(&self, host: &str, port: u16) -> Config {
        let mut c = self.clone();
        c.host = Host::Tcp(host.to_owned());
        c.port = port;
        c.user = None;
        c.password = self.sentinel_password.clone();
        #[cfg(feature = "unstable-grants")]
        {
            c.password_secret = None;
        }
        c.database = 0;
        c.sentinel = None;
        c.sentinel_password = None;
        c
    }

    /// The settings for the primary a sentinel named.
    #[cfg(feature = "sentinel")]
    pub(crate) fn for_primary(&self, host: &str, port: u16) -> Config {
        let mut c = self.clone();
        c.host = Host::Tcp(host.to_owned());
        c.port = port;
        c.sentinel = None;
        c.sentinel_password = None;
        c
    }

    /// Reads a connection URL:
    ///
    /// ```text
    /// redis://[[user]:password@]host[:port][/database][?param=value&...]
    /// rediss://...                       (the same, over TLS)
    /// redis+unix:///path/to/redis.sock[?db=N&...]
    /// unix:///path/to/redis.sock[?db=N&...]
    /// redis+sentinel://[[user]:password@]host[:port][,host[:port]...]/master[/database][?...]
    /// rediss+sentinel://...              (the same, over TLS)
    /// ```
    ///
    /// User and password are percent-decoded; `redis://:secret@host` gives
    /// a password alone. The host can be an IPv6 address in brackets.
    ///
    /// The parameters understood are `db` (the database, for a Unix socket),
    /// `client-name`, `connect-timeout` and `response-timeout` (seconds, as
    /// `0.5` or `10`), `cacert` (a PEM file of certificate authorities
    /// to trust instead of the machine's, for `rediss://`), and
    /// `tls=disable` (no TLS on purpose, which lets a `redis://` URL send its
    /// password to another machine in clear text); any other is an error
    /// rather than being ignored.
    ///
    /// A `redis+sentinel://` URL (with the `sentinel` feature) lists the
    /// sentinels, port 26379 unless given, and names the master they watch
    /// in its path; it is the same as [`sentinels`](Self::sentinels). The
    /// user and password are the primary's; the sentinels' own goes in the
    /// `sentinel-password` parameter.
    pub fn from_url(url: &str) -> Result<Self, Error> {
        parse_url(url)
    }

    /// The same settings for another server of a Redis Cluster: a node
    /// that the cluster announced. TLS names the node's host.
    #[cfg(feature = "cluster")]
    pub(crate) fn for_node(&self, host: &str, port: u16) -> Config {
        let mut c = self.clone();
        c.host = Host::Tcp(host.to_owned());
        c.port = port;
        c
    }

    /// Where the server is, for messages.
    pub(crate) fn target(&self) -> String {
        #[cfg(feature = "sentinel")]
        if let Some(s) = &self.sentinel {
            return s.describe();
        }
        match &self.host {
            Host::Tcp(h) if h.contains(':') => format!("[{h}]:{}", self.port),
            Host::Tcp(h) => format!("{h}:{}", self.port),
            Host::Unix(path) => path.display().to_string(),
        }
    }

    /// Whether the host is this machine: a Unix socket or a loopback address.
    pub(crate) fn is_local(&self) -> bool {
        match &self.host {
            Host::Unix(_) => true,
            Host::Tcp(h) => {
                h.eq_ignore_ascii_case("localhost")
                    || h.parse::<std::net::IpAddr>().is_ok_and(|ip| match ip {
                        std::net::IpAddr::V4(v4) => v4.is_loopback(),
                        std::net::IpAddr::V6(v6) => {
                            v6.is_loopback()
                                || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
                        }
                    })
            }
        }
    }

    fn has_password(&self) -> bool {
        #[cfg(feature = "unstable-grants")]
        if self.password_secret.is_some() {
            return true;
        }
        self.password.is_some()
    }

    /// The connector to use, or `None` for no TLS. Without TLS chosen
    /// either way, a password bound for another machine is refused rather
    /// than sent in clear text.
    #[cfg(feature = "tls")]
    pub(crate) fn tls_connector(&self) -> Result<Option<TlsConnector>, Error> {
        match (&self.tls, &self.host) {
            (Some(Tls::Verify(connector)), Host::Tcp(_)) => Ok(Some(connector.clone())),
            _ => self.check_plain().map(|()| None),
        }
    }

    /// `Ok` when a connection with this configuration may go without TLS:
    /// over a Unix socket, with TLS turned off, or with no password for
    /// another machine. Without the `tls` feature, every connection is
    /// checked with this alone.
    pub(crate) fn check_plain(&self) -> Result<(), Error> {
        match (&self.tls, &self.host) {
            (_, Host::Unix(_)) | (Some(Tls::Disable), _) => Ok(()),
            #[cfg(feature = "tls")]
            (Some(Tls::Verify(_)), _) => Ok(()),
            (None, _) if self.has_password() && !self.is_local() => Err(Error::config(format!(
                "giong-redis does not send a password in clear text to another machine ({}): \
                 anyone on the path could read it. Use rediss:// (TLS{}), or, on a network you \
                 trust, add ?tls=disable to the URL (Config::tls(Tls::Disable) in code)",
                self.target(),
                if cfg!(feature = "tls") {
                    ""
                } else {
                    ", which needs giong-redis's `tls` feature, on by default"
                }
            ))),
            (None, _) => Ok(()),
        }
    }

    /// What a connection checks before it starts: `Ok(true)` when it goes
    /// without TLS.
    #[cfg(test)]
    pub(crate) fn plain(&self) -> Result<bool, Error> {
        #[cfg(feature = "tls")]
        return self.tls_connector().map(|tls| tls.is_none());
        #[cfg(not(feature = "tls"))]
        return self.check_plain().map(|()| true);
    }
}

/// TLS checked against the machine's certificate authorities, loaded for each
/// URL that needs them. If they cannot be, the URL is refused.
#[cfg(feature = "tls")]
fn system_tls() -> Result<TlsConnector, Error> {
    TlsConnector::with_system_roots().map_err(|e| {
        Error::config(format!(
            "rediss:// uses TLS checked against the machine's certificate authorities, but \
             they could not be loaded ({e}){}",
            // A sealed process cannot open a file of its own either.
            if giong::sandbox::cannot_open_files() {
                ""
            } else {
                "; give the server's authority with ?cacert=/path/ca.pem or Config::tls"
            }
        ))
    })
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("Config");
        d.field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<hidden>"))
            .field("database", &self.database)
            .field("client_name", &self.client_name)
            .field("tls", &self.tls)
            .field("connect_timeout", &self.connect_timeout)
            .field("response_timeout", &self.response_timeout)
            .field("max_reply_size", &self.max_reply_size);
        #[cfg(feature = "sentinel")]
        d.field("sentinels", &self.sentinel).field(
            "sentinel_password",
            &self.sentinel_password.as_ref().map(|_| "<hidden>"),
        );
        d.finish()
    }
}

impl FromStr for Config {
    type Err = Error;

    fn from_str(url: &str) -> Result<Self, Error> {
        parse_url(url)
    }
}

fn percent_decode(s: &str, what: &str) -> Result<String, Error> {
    let bytes = s.as_bytes();
    // The bytes may be a password: wiped unless they are kept, also when the
    // URL turns out to be malformed half way. Sized so that nothing moves.
    let mut out = Wiped::new(Vec::with_capacity(bytes.len()));
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok())
                .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()))
                .and_then(|h| u8::from_str_radix(h, 16).ok())
                .ok_or_else(|| {
                    Error::config(format!(
                        "the {what} in the URL has a '%' that is not followed by two hex digits; \
                         write a literal % as %25"
                    ))
                })?;
            out.push(hex);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(std::mem::take(&mut *out)).map_err(|e| {
        crate::secret::Wipe::wipe(&mut e.into_bytes());
        Error::config(format!("the {what} in the URL is not UTF-8 once decoded"))
    })
}

fn seconds(value: &str, name: &str) -> Result<Duration, Error> {
    value
        .parse::<f64>()
        .ok()
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
        .ok_or_else(|| {
            Error::config(format!(
                "{name}={value:?} in the URL is not a number of seconds (such as 0.5 or 10)"
            ))
        })
}

fn parse_url(url: &str) -> Result<Config, Error> {
    parse(url).map_err(|e| {
        // An `@` after the first `/` or `?` is most likely the end of a
        // password holding an unescaped `/` or `?`: the URL was cut in
        // the wrong place, and the message would quote a piece of the
        // password as a port, a path or a parameter. Say what to fix
        // instead, quoting nothing.
        let Some((scheme, rest)) = url.split_once("://") else {
            return e;
        };
        let cut = rest.find(['/', '?']);
        if matches!(
            scheme,
            "redis" | "rediss" | "redis+sentinel" | "rediss+sentinel"
        ) && cut.is_some_and(|i| rest[i..].contains('@'))
        {
            Error::config(
                "the URL could not be read, and it has an @ after a / or ?: if the password (or \
                 the user name) holds one of them, percent-encode it (/ as %2F, ? as %3F, @ as \
                 %40)",
            )
        } else {
            e
        }
    })
}

/// `host[:port]` or `[ipv6][:port]`, the host lowercased and the port
/// `default` when not given.
fn host_port(hostport: &str, default: u16) -> Result<(String, u16), Error> {
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (host, after) = v6
            .split_once(']')
            .ok_or_else(|| Error::config("an IPv6 address in the URL is missing its closing ]"))?;
        let port = match after {
            "" => None,
            p => Some(p.strip_prefix(':').ok_or_else(|| {
                Error::config("after an IPv6 address in brackets comes :port or nothing")
            })?),
        };
        (host, port)
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (hostport, None),
        }
    };
    if host.is_empty() {
        return Err(Error::config(
            "the URL has no host; for a Unix socket write redis+unix:///path/to/redis.sock",
        ));
    }
    let port = match port {
        None => default,
        Some(p) => p.parse().ok().filter(|&p| p != 0).ok_or_else(|| {
            Error::config(format!(
                "the port {p:?} in the URL is not a number from 1 to 65535"
            ))
        })?,
    };
    Ok((host.to_ascii_lowercase(), port))
}

fn parse(url: &str) -> Result<Config, Error> {
    let (scheme, rest) = url.split_once("://").ok_or_else(|| {
        Error::config(
            "a connection URL starts with redis://, rediss:// or redis+unix://, as in \
             redis://:password@host:6379/0",
        )
    })?;
    let (rest, query) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (rest, None),
    };
    let mut config = Config::new();
    let mut tls = false;
    match scheme {
        "redis" | "rediss" | "redis+sentinel" | "rediss+sentinel" => {
            tls = scheme.starts_with("rediss");
            if tls && cfg!(not(feature = "tls")) {
                return Err(Error::config(format!(
                    "a {scheme}:// URL asks for TLS, which needs giong-redis's `tls` feature: \
                     it is on by default, so remove default-features = false from its line in \
                     Cargo.toml (or write redis:// on a network you trust)"
                )));
            }
            let sentinel = scheme.ends_with("+sentinel");
            if sentinel && cfg!(not(feature = "sentinel")) {
                return Err(Error::config(format!(
                    "a {scheme}:// URL needs giong-redis's `sentinel` feature: add \
                     features = [\"sentinel\"] to its line in Cargo.toml"
                )));
            }
            let (authority, path) = match rest.split_once('/') {
                Some((a, p)) => (a, p),
                None => (rest, ""),
            };
            let hostport = match authority.rsplit_once('@') {
                Some((userinfo, hostport)) => {
                    let (user, password) = match userinfo.split_once(':') {
                        Some((u, p)) => (u, Some(p)),
                        None => (userinfo, None),
                    };
                    if !user.is_empty() {
                        config.user = Some(percent_decode(user, "user name")?);
                    }
                    if let Some(p) = password {
                        config.password =
                            Some(Password(Wiped::new(percent_decode(p, "password")?)));
                    } else if !user.is_empty() {
                        return Err(Error::config(
                            "the URL has a user name but no password; Redis logs in with both \
                             (redis://user:password@host), or with a password alone \
                             (redis://:password@host)",
                        ));
                    }
                    hostport
                }
                None => authority,
            };
            if sentinel {
                #[cfg(feature = "sentinel")]
                {
                    let mut sentinels = Vec::new();
                    for one in hostport.split(',') {
                        let (host, port) = host_port(one, 26379)?;
                        sentinels.push(if host.contains(':') {
                            format!("[{host}]:{port}")
                        } else {
                            format!("{host}:{port}")
                        });
                    }
                    let path = path.trim_end_matches('/');
                    let (master, database) = match path.split_once('/') {
                        Some((m, d)) => (m, Some(d)),
                        None => (path, None),
                    };
                    if master.is_empty() {
                        return Err(Error::config(
                            "the path of a redis+sentinel:// URL is the name of the master the \
                             sentinels watch, as in redis+sentinel://s1:26379,s2:26379/mymaster",
                        ));
                    }
                    let master = percent_decode(master, "master name")?;
                    let sentinels: Vec<&str> = sentinels.iter().map(String::as_str).collect();
                    config = config.sentinels(&master, &sentinels);
                    if let Some(d) = database {
                        config.database = d.parse().map_err(|_| {
                            Error::config(format!(
                                "after the master's name, the path of a redis+sentinel:// URL \
                                 is the database number, not {d:?}"
                            ))
                        })?;
                    }
                }
            } else {
                let (host, port) = host_port(hostport, config.port)?;
                config.host = Host::Tcp(host);
                config.port = port;
                let path = path.trim_end_matches('/');
                if !path.is_empty() {
                    config.database = path.parse().map_err(|_| {
                        Error::config(format!(
                            "the path of the URL is the database number, not {path:?}"
                        ))
                    })?;
                }
            }
        }
        "redis+unix" | "unix" => {
            // On Windows also `redis+unix://C:/run/redis.sock`.
            if !is_socket_path(rest) {
                return Err(Error::config(
                    "a Unix socket URL has an absolute path: redis+unix:///run/redis/redis.sock",
                ));
            }
            let path = percent_decode(rest, "socket path")?;
            // `unix:///C:/run/redis.sock`: on Windows the path is what
            // follows the slash in front of the drive letter.
            let path = match path.strip_prefix('/') {
                Some(p) if cfg!(windows) && std::path::Path::new(p).is_absolute() => p.to_owned(),
                _ => path,
            };
            config.host = Host::Unix(PathBuf::from(path));
        }
        other => {
            return Err(Error::config(format!(
                "the URL scheme {other}:// is not one giong-redis knows; use redis://, rediss://, \
                 redis+unix:// or redis+sentinel://"
            )))
        }
    }
    let mut cacert = None;
    let mut disable = false;
    for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode(value, name)?;
        match name {
            "db" => {
                config.database = value.parse().map_err(|_| {
                    Error::config(format!("db={value:?} in the URL is not a database number"))
                })?
            }
            "client-name" => config.client_name = Some(value),
            "connect-timeout" => config.connect_timeout = seconds(&value, name)?,
            "response-timeout" => config.response_timeout = seconds(&value, name)?,
            "cacert" => cacert = Some(value),
            #[cfg(feature = "sentinel")]
            "sentinel-password" if config.sentinel.is_some() => {
                config.sentinel_password = Some(Password(Wiped::new(value)))
            }
            "sentinel-password" => {
                return Err(Error::config(
                    "sentinel-password is for a redis+sentinel:// URL (and giong-redis's \
                     `sentinel` feature)",
                ))
            }
            "tls" if value == "disable" => disable = true,
            "tls" => {
                return Err(Error::config(format!(
                    "tls={value:?} in the URL is not understood: the only value is tls=disable \
                     (for TLS, write rediss://)"
                )))
            }
            other => {
                return Err(Error::config(format!(
                    "the URL parameter {other:?} is not one giong-redis knows (db, client-name, \
                     connect-timeout, response-timeout, cacert, tls, sentinel-password)"
                )))
            }
        }
    }
    if disable {
        if tls {
            return Err(Error::config(
                "tls=disable contradicts rediss://, which means TLS; write redis:// for no TLS",
            ));
        }
        config.tls = Some(Tls::Disable);
    }
    if let Some(path) = cacert {
        if !tls {
            return Err(Error::config(
                "cacert is for TLS, which a redis:// URL does not use; write rediss://",
            ));
        }
        #[cfg(not(feature = "tls"))]
        let _ = path;
        #[cfg(feature = "tls")]
        {
            let pem = giong::companion::read_granted(path.as_ref()).map_err(|e| {
                let message = format!("cannot read the cacert file {path}");
                // A refusal by a capability grant keeps its code.
                match giong::error::code(&e) {
                    Some(_) => Error::io(ErrorKind::Config, message, e),
                    None => Error::config(format!("{message}: {e}")),
                }
            })?;
            let connector = TlsConnector::with_root_pem(&pem)
                .map_err(|e| Error::config(format!("the cacert file {path} is not usable: {e}")))?;
            config.tls = Some(Tls::Verify(connector));
        }
    } else if tls {
        #[cfg(feature = "tls")]
        {
            config.tls = Some(Tls::Verify(system_tls()?));
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On Windows a path with a drive letter names a socket too, in a URL
    /// as well.
    #[cfg(windows)]
    #[test]
    fn windows_paths_are_sockets() {
        let c = Config::new().host(r"C:\redis\redis.sock");
        assert_eq!(c.host, Host::Unix(r"C:\redis\redis.sock".into()));
        let c = Config::from_url("redis+unix:///C:/run/redis.sock").unwrap();
        assert_eq!(c.host, Host::Unix("C:/run/redis.sock".into()));
        let c = Config::from_url("redis+unix://C:/run/redis.sock").unwrap();
        assert_eq!(c.host, Host::Unix("C:/run/redis.sock".into()));
    }

    /// Without the `tls` feature, a URL that asks for TLS fails with
    /// GIONG-E3201 naming the feature; the rest works as with it.
    #[cfg(not(feature = "tls"))]
    #[test]
    fn without_the_tls_feature_rediss_names_the_feature() {
        use giong::error::Code;
        for url in [
            "rediss://cache.internal",
            "rediss://:pw@cache.internal/?cacert=/ca.pem",
            "rediss+sentinel://s1/m",
        ] {
            let e = Config::from_url(url).unwrap_err();
            assert_eq!(e.kind(), crate::ErrorKind::Config, "{url}");
            assert_eq!(e.giong_code(), Code::RedisConfig, "{url}");
            assert!(e.to_string().contains("`tls` feature"), "{url}: {e}");
        }
        // A password for another machine: refused, and the way to TLS named.
        let c = Config::from_url("redis://:pw@cache.internal").unwrap();
        let e = c.plain().unwrap_err();
        assert!(e.to_string().contains("`tls` feature"), "{e}");
        assert!(Config::from_url("redis://:pw@cache.internal/?tls=disable")
            .unwrap()
            .plain()
            .unwrap());
        assert!(Config::from_url("redis://cache.internal")
            .unwrap()
            .plain()
            .unwrap());
    }

    #[test]
    fn urls_are_read_strictly() {
        let c =
            Config::from_url("redis://app:s%40cret@Cache.Internal:6380/3?client-name=web").unwrap();
        assert_eq!(c.host, Host::Tcp("cache.internal".into()));
        assert_eq!(c.port, 6380);
        assert_eq!(c.user.as_deref(), Some("app"));
        assert_eq!(c.password.as_deref(), Some("s@cret"));
        assert_eq!(c.database, 3);
        assert_eq!(c.client_name.as_deref(), Some("web"));
        // A password for another machine is not sent in clear text...
        let refused = c.plain().unwrap_err();
        assert_eq!(refused.kind(), crate::ErrorKind::Config);
        assert!(refused.to_string().contains("rediss://"), "{refused}");
        // ...unless the URL says the network is trusted,
        let c = Config::from_url("redis://:pw@cache.internal/?tls=disable").unwrap();
        assert!(c.plain().unwrap());
        // or the code does.
        let c = Config::new()
            .host("10.0.0.7")
            .password("pw")
            .tls(Tls::Disable);
        assert!(c.plain().unwrap());
        // Without a password, or to this machine, nothing secret goes out.
        for url in [
            "redis://cache.internal",
            "redis://:pw@localhost",
            "redis://:pw@127.0.0.2",
            "redis://:pw@[::1]",
            "redis://:pw@[::ffff:127.0.0.1]",
            "redis+unix:///run/redis.sock",
        ] {
            let c = Config::from_url(url).unwrap();
            assert!(c.plain().unwrap(), "{url}");
        }
        assert!(Config::from_url("rediss://h/?tls=disable").is_err());
        assert!(Config::from_url("redis://h/?tls=verify").is_err());

        let c = Config::from_url("redis://:pw@[::1]/").unwrap();
        assert_eq!(c.host, Host::Tcp("::1".into()));
        assert_eq!(c.port, 6379);
        assert_eq!(c.user, None);
        assert_eq!(c.password.as_deref(), Some("pw"));
        assert_eq!(c.target(), "[::1]:6379");

        let c =
            Config::from_url("redis+unix:///run/redis.sock?db=5&response-timeout=0.25").unwrap();
        assert_eq!(c.host, Host::Unix("/run/redis.sock".into()));
        assert_eq!(c.database, 5);
        assert_eq!(c.response_timeout, Duration::from_millis(250));
        assert!(Config::from_url("unix:///tmp/r.sock").is_ok());

        for bad in [
            "http://host",
            "redis://",
            "redis://host:0",
            "redis://host:99999",
            "redis://host/x",
            "redis://host?nope=1",
            "redis://user@host",
            "redis://host?connect-timeout=soon",
            "redis://[::1",
            "redis+unix://relative.sock",
            "redis://host?cacert=/x.pem",
            "redis://:%zz@host",
            "redis://:%+5@host",
        ] {
            let e = Config::from_url(bad).unwrap_err();
            assert_eq!(e.kind(), crate::ErrorKind::Config, "{bad}");
        }
    }

    #[test]
    fn a_password_cut_short_by_an_unescaped_character_is_not_quoted() {
        // Before, the password's pieces were quoted as a port, a path or a
        // parameter name: `the port "pa" in the URL is not a number`.
        for url in [
            "redis://:pa/ss@cache:6379",
            "redis://app:pa?ss@cache:6379",
            "redis://:secret/9@cache/0",
            "rediss://app:x?y@host",
        ] {
            let e = Config::from_url(url).unwrap_err().to_string();
            assert!(e.contains("percent-encode"), "{url}: {e}");
            for piece in ["pa", "ss", "secret", "9", "y"] {
                assert!(!e.contains(&format!("\"{piece}")), "{url}: {e}");
            }
        }
        // An @ in a parameter is fine when the URL reads.
        let c = Config::from_url("redis://host?client-name=me@here").unwrap();
        assert_eq!(c.client_name.as_deref(), Some("me@here"));
        // Encoded, the same passwords work.
        let c = Config::from_url("redis://app:pa%3Fss%2F@cache:6379").unwrap();
        assert_eq!(c.password.as_deref(), Some("pa?ss/"));
    }

    #[test]
    fn the_password_is_not_shown() {
        let c = Config::new().password("hunter2");
        assert!(!format!("{c:?}").contains("hunter2"));
    }

    /// A file a URL names is read under the grant of the code that parses
    /// it: also when the name is a link out of a granted directory.
    #[cfg(all(feature = "unstable-grants", feature = "tls", unix))]
    #[test]
    fn a_file_in_a_url_needs_a_grant() {
        use giong::error::Code;
        use giong::grant::{Access, Grant};
        let base = std::env::temp_dir().join(format!("giong-redis-url-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("in")).unwrap();
        let base = std::fs::canonicalize(base).unwrap();
        let (dir, other) = (base.join("in"), base.join("other.pem"));
        std::fs::write(&other, "not a certificate").unwrap();
        std::fs::write(dir.join("in.pem"), "not a certificate").unwrap();
        std::os::unix::fs::symlink(&other, dir.join("link.pem")).unwrap();
        let code = |url: String| {
            let e = Config::from_url(&url).unwrap_err();
            let mut source = std::error::Error::source(&e);
            while let Some(s) = source {
                if let Some(io) = s.downcast_ref::<std::io::Error>() {
                    return giong::error::code(io);
                }
                source = s.source();
            }
            None
        };
        // The first is read (and holds no certificate); the others are not.
        let named_only = |inside: String, link: String, outside: String| {
            assert_ne!(code(inside), Some(Code::GrantDenied));
            assert_eq!(code(link), Some(Code::GrantDenied));
            assert_eq!(code(outside), Some(Code::GrantDenied));
        };
        let grant = Grant::builder("files")
            .files(&dir, Access::ReadOnly)
            .build()
            .unwrap();
        let work = async {
            let url = |file: &std::path::Path| format!("rediss://h/?cacert={}", file.display());
            named_only(
                url(&dir.join("in.pem")),
                url(&dir.join("link.pem")),
                url(&other),
            );
        };
        giong::block_on(grant.scope(|| work));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
