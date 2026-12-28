//! Where to connect and how.

use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::secret::Wiped;
use giong_tls::TlsConnector;

use crate::error::{Error, ErrorKind};

/// The longest statement timeout the servers take: a year (MariaDB's
/// `max_statement_time`, and `lock_wait_timeout` on both).
const MAX_STATEMENT_TIMEOUT: Duration = Duration::from_secs(365 * 24 * 3600);

/// How the connection is encrypted.
///
/// More ways may be added (pinning a certificate, a client certificate), so
/// a `match` on it needs a `_` arm.
#[derive(Clone)]
#[non_exhaustive]
pub enum Tls {
    /// No TLS. Use it only on a network you trust: anyone on the path can
    /// read and change what is sent, though not the password, which is
    /// always scrambled or encrypted.
    Disable,
    /// TLS, checking the server's certificate with this connector. The
    /// connectors `TlsConnector`'s constructors make check it against their
    /// trusted authorities and against the host name the client connects to
    /// (`ssl-mode=VERIFY_IDENTITY`); [`Tls::verify_ca`] makes one that checks
    /// the authority only. The connection fails if the server does not
    /// support TLS.
    Verify(TlsConnector),
}

impl Tls {
    /// TLS that checks the server's certificate against the authorities in
    /// `pem`, but not against the host name: `ssl-mode=VERIFY_CA`.
    ///
    /// This is for the certificates MySQL generates when it is installed,
    /// which name no host: pass the server's own `ca.pem` (from its data
    /// directory). Use it only with an authority that signs for this server
    /// alone; with a public one, a certificate it issued for any name would
    /// pass. Where the certificate names the host, use `Tls::Verify` with
    /// [`TlsConnector::with_root_pem`], which checks both.
    pub fn verify_ca(pem: &[u8]) -> Result<Tls, Error> {
        crate::tls::chain_only(pem).map(Tls::Verify)
    }
}

impl fmt::Debug for Tls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Tls::Disable => f.write_str("Disable"),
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

/// Connection settings: where the server is, who to log in as, and the limits
/// that apply to the connection.
///
/// Build one with [`Config::from_url`] or with the setters:
///
/// ```
/// use std::time::Duration;
/// use giong_mysql::Config;
///
/// let config = Config::from_url("mysql://app:secret@db.internal:3306/shop?ssl-mode=VERIFY_IDENTITY")?;
///
/// let same_place = Config::new()
///     .host("db.internal")
///     .user("app")
///     .password("secret")
///     .database("shop")
///     .statement_timeout(Duration::from_secs(5));
/// # Ok::<_, giong_mysql::Error>(())
/// ```
///
/// Every limit has a finite default, documented on its setter: opening a
/// connection, a `SELECT`, a wait for a lock and a result all have a bound.
/// What a write does once it holds its locks is bounded on MariaDB (by the
/// statement timeout) but not on MySQL, which has no limit on it; see
/// [`statement_timeout`](Self::statement_timeout).
///
/// **TLS.** Unless [`tls`](Self::tls) or `ssl-mode` says otherwise, a TCP
/// connection to anything but a loopback address uses TLS and checks the
/// server's certificate against the certificate authorities installed on the
/// machine; connections over a Unix socket or to a loopback address do not
/// use TLS.
///
/// **Passwords.** The password never crosses the network in clear text. With
/// `caching_sha2_password` (MySQL 8's default), a server that has not seen
/// the user since it started asks for the password itself: it is sent over
/// TLS or a Unix socket, or encrypted with the server's RSA key. That key is
/// asked of the server only on a loopback connection, where nobody can
/// replace it on the way; elsewhere, use TLS or give the key with
/// [`server_public_key`](Self::server_public_key).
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
    pub(crate) database: Option<String>,
    pub(crate) application_name: Option<String>,
    pub(crate) session: Vec<(String, String)>,
    tls: Option<Tls>,
    system_roots: Arc<OnceLock<TlsConnector>>,
    pub(crate) server_public_key: Option<Arc<[u8]>>,
    pub(crate) connect_timeout: Duration,
    pub(crate) statement_timeout: Duration,
    pub(crate) max_result_size: usize,
    pub(crate) statement_cache: usize,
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
    /// `db.internal:3306/app`.
    pub(crate) fn describe(&self) -> String {
        let server = match &self.host {
            Host::Tcp(host) if host.contains(':') => format!("[{host}]:{}", self.port),
            Host::Tcp(host) => format!("{host}:{}", self.port),
            Host::Unix(path) => path.display().to_string(),
        };
        match &self.database {
            Some(db) => format!("{server}/{db}"),
            None => server,
        }
    }

    /// Settings for `localhost:3306`, with no user yet and the default
    /// limits.
    pub fn new() -> Self {
        Self {
            host: Host::Tcp("localhost".to_owned()),
            port: 3306,
            user: None,
            password: None,
            #[cfg(feature = "unstable-grants")]
            password_secret: None,
            database: None,
            application_name: None,
            session: Vec::new(),
            tls: None,
            system_roots: Arc::new(OnceLock::new()),
            server_public_key: None,
            connect_timeout: Duration::from_secs(10),
            statement_timeout: Duration::from_secs(30),
            max_result_size: 64 << 20,
            statement_cache: 64,
        }
    }

    /// The server's host: a DNS name, an IP address, or the absolute path of
    /// its Unix socket (such as `/var/run/mysqld/mysqld.sock`; on Windows a
    /// path such as `C:\mysql\mysql.sock`, though MySQL and MariaDB on
    /// Windows offer named pipes instead, which giong-mysql does not speak:
    /// connect over TCP there).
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

    /// The server's port, 3306 by default.
    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// The user to log in as. Required.
    pub fn user(mut self, user: &str) -> Self {
        self.user = Some(user.to_owned());
        self
    }

    /// The password, if the user has one.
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
    /// name as the server's); otherwise logging in fails with `GIONG-E0054`.
    /// A password set with [`password`](Self::password) is used first.
    #[cfg(feature = "unstable-grants")]
    pub fn password_secret(mut self, secret: giong::grant::SecretRef) -> Self {
        self.password_secret = Some(secret);
        self
    }

    /// The database to use; none by default, so that SQL must name its
    /// tables as `database.table`.
    pub fn database(mut self, database: &str) -> Self {
        self.database = Some(database.to_owned());
        self
    }

    /// The name the server shows for this connection, as the `program_name`
    /// connection attribute (in `performance_schema.session_connect_attrs`).
    pub fn application_name(mut self, name: &str) -> Self {
        self.application_name = Some(name.to_owned());
        self
    }

    /// Sets a session variable when connecting: `SET SESSION name = value`.
    ///
    /// `value` is SQL, so a string needs quotes:
    /// `.session_variable("sql_mode", "'STRICT_ALL_TABLES'")` or
    /// `.session_variable("transaction_isolation", "'READ-COMMITTED'")`. The
    /// value must be one expression: a `;`, a comment, a backslash or a `,`
    /// outside quotes and parentheses is refused when connecting, so that a
    /// value cannot set another variable (`'', autocommit = 0`). The name
    /// must be a plain identifier. They are set again whenever a pooled
    /// connection's session is reset.
    ///
    /// The variables giong-mysql sets itself are refused: the character set
    /// (`character_set_*`, `collation_connection`, always `utf8mb4`),
    /// `time_zone` (UTC, see [`types`](crate::types)), `max_execution_time`
    /// and `max_statement_time` (see
    /// [`statement_timeout`](Self::statement_timeout)), `autocommit` (on;
    /// transactions are [`Client::transaction`](crate::Client::transaction))
    /// and the `session_track_*` variables the pool relies on.
    /// `lock_wait_timeout` may be set, and then replaces the one taken from
    /// the statement timeout.
    pub fn session_variable(mut self, name: &str, value: &str) -> Self {
        self.session.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Whether and how to use TLS (see [the type's documentation](Self) for
    /// what happens when this is not set).
    pub fn tls(mut self, tls: Tls) -> Self {
        self.tls = Some(tls);
        self
    }

    /// The server's RSA public key (PEM), to encrypt the password with
    /// when the server asks for it on a connection without TLS. Copy it from
    /// the server's data directory (`public_key.pem`) or from
    /// `SHOW STATUS LIKE 'Caching_sha2_password_rsa_public_key'`.
    pub fn server_public_key(mut self, pem: &[u8]) -> Self {
        self.server_public_key = Some(pem.into());
        self
    }

    /// The longest that opening a connection may take, from name resolution
    /// to the end of authentication: 10 seconds by default.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// The longest a statement may run on the server before the server stops
    /// it: 30 seconds by default.
    ///
    /// On MySQL it is set as the session's `max_execution_time`, which MySQL
    /// applies to read-only `SELECT` statements only (error 3024), rounded up
    /// to whole milliseconds; and, rounded up to whole seconds, as its
    /// `lock_wait_timeout`, so that a statement waiting for a table or
    /// metadata lock (`LOCK TABLES` elsewhere, an `ALTER TABLE` running) gives
    /// up after it too (error 1205). A write waiting for a row lock gives up
    /// after `innodb_lock_wait_timeout` (50 seconds unless the server sets
    /// otherwise); a write that holds its locks and runs long is not stopped
    /// by MySQL. Run migrations that take longer with a configuration of
    /// their own.
    ///
    /// On MariaDB it is set as `max_statement_time`, which stops every
    /// statement, writes and DDL included (error 1969), and as
    /// `lock_wait_timeout` too.
    ///
    /// The servers take at most a year (MariaDB's `max_statement_time` and
    /// `lock_wait_timeout`) and about 49 days for MySQL's
    /// `max_execution_time` (`u32::MAX` milliseconds): a longer timeout,
    /// `Duration::MAX` included, is sent as those maximums.
    pub fn statement_timeout(mut self, timeout: Duration) -> Self {
        self.statement_timeout = timeout.clamp(Duration::from_millis(1), MAX_STATEMENT_TIMEOUT);
        self
    }

    /// The largest result one statement may return, in bytes of row data:
    /// 64 MiB by default. A larger result fails with
    /// [`ErrorKind::TooLarge`](crate::ErrorKind::TooLarge), and the
    /// connection stays usable.
    pub fn max_result_size(mut self, bytes: usize) -> Self {
        self.max_result_size = bytes;
        self
    }

    /// How many prepared statements each connection keeps, 64 by default.
    ///
    /// Every statement is prepared on the server the first time a connection
    /// runs it, and kept, so running it again takes one round trip instead
    /// of two. The least recently used statement is closed when the cache is
    /// full. 0 prepares and closes every statement each time it runs.
    ///
    /// The server's `max_prepared_stmt_count` (16,382 by default) bounds the
    /// statements of all its clients together, so size this from the number
    /// of connections: processes × workers × pool size × this capacity must
    /// stay below it, with room for the other applications on the server.
    /// 64 allows 255 connections. When the server's limit is reached anyway
    /// (error 1461), the connection's prepares take turns: each closes the
    /// statements the connection is not using and tries again, pausing
    /// between tries, and fails once no prepare on the connection has
    /// succeeded for a second.
    pub fn statement_cache_capacity(mut self, statements: usize) -> Self {
        self.statement_cache = statements;
        self
    }

    /// Reads a connection URL:
    ///
    /// ```text
    /// mysql://user:password@host:port/database?param=value&...
    /// ```
    ///
    /// User, password and database are percent-decoded. The host can be an
    /// IPv6 address in brackets, or empty with the socket in a `socket`
    /// parameter: `mysql://app@/shop?socket=/var/run/mysqld/mysqld.sock`.
    ///
    /// The parameters understood are `ssl-mode`, `ssl-ca`, `socket`,
    /// `server-public-key-path`, `connect-timeout` (seconds) and
    /// `application-name`; any other is an error rather than being ignored.
    /// `ssl-ca` is a PEM file of authorities to trust instead of the
    /// machine's. `ssl-mode` is one of:
    ///
    /// * `DISABLED`: no TLS.
    /// * `VERIFY_IDENTITY`: the certificate is checked against the
    ///   authorities and the host name.
    /// * `VERIFY_CA`: the certificate is checked against the authorities in
    ///   `ssl-ca`, which it needs, and not against the host name; for the
    ///   certificates MySQL generates itself (see [`Tls::verify_ca`]).
    /// * `REQUIRED`: like `VERIFY_CA` when `ssl-ca` is given, as in MySQL's
    ///   own client; without it, like `VERIFY_IDENTITY` against the machine's
    ///   authorities, which is stricter than MySQL's client (it checks
    ///   nothing then, so anyone on the path could pose as the server).
    /// * `PREFERRED` is refused: it falls back to no TLS without a word.
    ///
    /// The user name, the password and the database name are
    /// percent-decoded: write `/` as `%2F`, `?` as `%3F` and `@` as `%40`
    /// in them. A URL with an `@` after the first `/` or `?` that would
    /// otherwise not read, or with an `@` in its database name, is refused
    /// with a message that quotes none of it, since a piece of a password
    /// with an unescaped `/` or `?` would end up in the message (or, as the
    /// database name, be sent to the wrong host).
    pub fn from_url(url: &str) -> Result<Self, Error> {
        parse_url(url)
    }

    /// Where the server is, for messages.
    pub(crate) fn target(&self) -> String {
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
                    || h.parse::<IpAddr>().is_ok_and(|ip| match ip {
                        IpAddr::V4(v4) => v4.is_loopback(),
                        IpAddr::V6(v6) => {
                            v6.is_loopback()
                                || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
                        }
                    })
            }
        }
    }

    /// Has `giong::sandbox::seal` load the machine's certificate authorities
    /// if the first connection, which may come after it, would.
    pub(crate) fn keep_system_roots(&self) {
        if self.tls.is_none() && !self.is_local() {
            giong_tls::keep_system_roots();
        }
    }

    /// Trusts the machine's certificate authorities: loaded once for all clones
    /// of this configuration. Only success is kept: what was in the way, such as
    /// no free descriptor, may be gone at the next connection.
    fn system_tls(&self) -> std::io::Result<TlsConnector> {
        if let Some(connector) = self.system_roots.get() {
            return Ok(connector.clone());
        }
        let loaded = TlsConnector::with_system_roots()?;
        Ok(self.system_roots.get_or_init(|| loaded).clone())
    }

    /// The connector to use, or `None` for no TLS.
    pub(crate) fn tls_connector(&self) -> Result<Option<TlsConnector>, Error> {
        match (&self.tls, &self.host) {
            (_, Host::Unix(_)) | (Some(Tls::Disable), _) => Ok(None),
            (Some(Tls::Verify(connector)), _) => Ok(Some(connector.clone())),
            (None, _) if self.is_local() => Ok(None),
            (None, Host::Tcp(host)) => {
                let connector = self.system_tls().map_err(|e| {
                    Error::new(
                        ErrorKind::Config,
                        format!(
                            "a connection to {host} uses TLS checked against the machine's \
                             certificate authorities, but they could not be loaded ({e}){}",
                            // A sealed process cannot open a file of its own either.
                            if giong::sandbox::cannot_open_files() {
                                ""
                            } else {
                                "; give the server's authority with ssl-ca=/path/ca.pem or \
                                 Config::tls, or add ssl-mode=DISABLED if the network is trusted"
                            }
                        ),
                    )
                })?;
                Ok(Some(connector))
            }
        }
    }

    /// The `SET` statement run after logging in, and again after each reset
    /// of the session.
    ///
    /// * The character set is set here as well as in the handshake: servers
    ///   that do not know the handshake's collation, or ignore it on purpose
    ///   (`skip-character-set-client-handshake`), fall back to their own
    ///   default without a word, and UTF-8 would then be stored as latin1.
    /// * `autocommit` is on whatever the server's default: the pool's shared
    ///   connections must not leave a transaction open.
    /// * The session trackers tell the pool when a statement changed the
    ///   session.
    pub(crate) fn session_sql(&self, server: crate::connect::Server) -> Result<String, Error> {
        let micros = self.statement_timeout.as_micros();
        let lock_secs = micros.div_ceil(1_000_000).clamp(1, 31_536_000);
        let mut sql = match server {
            crate::connect::Server::MySql => format!(
                "SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci, time_zone = '+00:00', \
                 max_execution_time = {}, lock_wait_timeout = {lock_secs}",
                micros.div_ceil(1000).min(u128::from(u32::MAX))
            ),
            crate::connect::Server::MariaDb => format!(
                "SET NAMES utf8mb4, time_zone = '+00:00', max_statement_time = {}.{:06}, \
                 lock_wait_timeout = {lock_secs}",
                micros / 1_000_000,
                micros % 1_000_000
            ),
        };
        sql.push_str(", autocommit = 1, session_track_state_change = ON");
        for (name, value) in &self.session {
            let plain =
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            if !plain {
                return Err(Error::config(format!(
                    "the session variable name {name:?} is not a plain identifier (letters, \
                     digits and _)"
                )));
            }
            let lower = name.to_ascii_lowercase();
            let reserved = matches!(
                lower.as_str(),
                "time_zone"
                    | "max_execution_time"
                    | "max_statement_time"
                    | "autocommit"
                    | "collation_connection"
                    | "names"
            ) || lower.starts_with("character_set_")
                || lower.starts_with("session_track_");
            if reserved {
                return Err(Error::config(format!(
                    "the session variable {name} is set by giong-mysql itself: the time zone is \
                     UTC, the character set utf8mb4 and autocommit on, the statement time limit \
                     comes from Config::statement_timeout, and the session trackers tell the \
                     pool when a session changed. Leave it out"
                )));
            }
            if let Err(why) = one_expression(value) {
                return Err(Error::config(format!(
                    "the value of the session variable {name} {why}: a value is one SQL \
                     expression, such as 'STRICT_ALL_TABLES' or 5; set each variable with its \
                     own session_variable call"
                )));
            }
            sql.push_str(&format!(", SESSION {name} = {value}"));
        }
        Ok(sql)
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<hidden>"))
            .field("database", &self.database)
            .field("application_name", &self.application_name)
            .field("session", &self.session)
            .field("tls", &self.tls)
            .field("server_public_key", &self.server_public_key.is_some())
            .field("connect_timeout", &self.connect_timeout)
            .field("statement_timeout", &self.statement_timeout)
            .field("max_result_size", &self.max_result_size)
            .field("statement_cache_capacity", &self.statement_cache)
            .finish()
    }
}

impl FromStr for Config {
    type Err = Error;

    fn from_str(url: &str) -> Result<Self, Error> {
        parse_url(url)
    }
}

/// Checks that `value` is one SQL expression, so that it cannot end the
/// `SET` it is put in (`;`), set another variable (`, autocommit = 0`, which
/// would bypass the variables refused above) or comment out the rest.
/// Commas inside parentheses and quotes are fine. A backslash is refused:
/// whether it escapes a quote depends on the server's `sql_mode`.
fn one_expression(value: &str) -> Result<(), &'static str> {
    let b = value.as_bytes();
    let (mut depth, mut i) = (0usize, 0);
    if value.trim().is_empty() {
        return Err("is empty");
    }
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                // A doubled quote stands for itself inside the string.
                i += 1;
                loop {
                    match b.get(i) {
                        None => return Err("has a quote that is not closed"),
                        Some(&c) if c == q && b.get(i + 1) == Some(&q) => i += 2,
                        Some(&c) if c == q => break,
                        Some(b'\\') => return Err("holds a backslash"),
                        Some(_) => i += 1,
                    }
                }
            }
            b'\\' => return Err("holds a backslash"),
            b'(' => depth += 1,
            b')' => {
                depth = depth
                    .checked_sub(1)
                    .ok_or("has a ')' that closes nothing")?
            }
            b';' => return Err("holds a ';'"),
            b',' if depth == 0 => return Err("holds a ',' outside parentheses and quotes"),
            b'#' => return Err("holds a comment"),
            b'-' if b.get(i + 1) == Some(&b'-') => return Err("holds a comment"),
            b'/' if b.get(i + 1) == Some(&b'*') => return Err("holds a comment"),
            _ => {}
        }
        i += 1;
    }
    if depth != 0 {
        return Err("has a '(' that is not closed");
    }
    Ok(())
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

fn parse_url(url: &str) -> Result<Config, Error> {
    // An `@` after the first `/` or `?` is most likely the end of a password
    // holding an unescaped `/` or `?`: the URL is cut in the wrong place, so
    // a piece of the password would be read as the port, the database name
    // or a parameter, and quoted in the error, or sent to the server as the
    // database name. Say what to fix instead, quoting nothing.
    let after_cut = |accepted: bool| {
        let Some((_, rest)) = url.split_once("://") else {
            return false;
        };
        let Some(cut) = rest.find(['/', '?']) else {
            return false;
        };
        if accepted {
            // Read without an error: only a database name holding an `@`
            // gives it away (parameters may hold one).
            let before_query = rest.split_once('?').map_or(rest, |(r, _)| r);
            before_query.get(cut..).is_some_and(|db| db.contains('@'))
        } else {
            rest[cut..].contains('@')
        }
    };
    let cut_password = |read: &str| {
        Error::config(format!(
            "the URL {read}has an @ after a / or ?: if the password (or the user name) holds one \
             of them, percent-encode it (/ as %2F, ? as %3F, @ as %40); write an @ in the \
             database name as %40 too"
        ))
    };
    match parse(url) {
        Ok(_) if after_cut(true) => Err(cut_password("")),
        Err(_) if after_cut(false) => Err(cut_password("could not be read, and it ")),
        result => result,
    }
}

fn parse(url: &str) -> Result<Config, Error> {
    let rest = url.strip_prefix("mysql://").ok_or_else(|| {
        Error::config(
            "a connection URL starts with mysql://, as in mysql://user:password@host:3306/database",
        )
    })?;
    let (rest, query) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (rest, None),
    };
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (rest, None),
    };
    let mut config = Config::new();
    let hostport = match authority.rsplit_once('@') {
        Some((userinfo, hostport)) => {
            let (user, password) = match userinfo.split_once(':') {
                Some((u, p)) => (u, Some(p)),
                None => (userinfo, None),
            };
            if !user.is_empty() {
                config.user = Some(percent_decode(user, "user")?);
            }
            if let Some(p) = password {
                config.password = Some(Password(Wiped::new(percent_decode(p, "password")?)));
            }
            hostport
        }
        None => authority,
    };
    if hostport.contains(',') {
        return Err(Error::config(
            "the URL names several hosts; giong-mysql connects to one, so give one host",
        ));
    }
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (addr, after) = v6.split_once(']').ok_or_else(|| {
            Error::config("an IPv6 address in the URL is missing its closing ']'")
        })?;
        let port = match after {
            "" => None,
            p => Some(p.strip_prefix(':').ok_or_else(|| {
                Error::config("an IPv6 address in the URL must be followed by :port or nothing")
            })?),
        };
        (format!("[{addr}]"), port)
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (percent_decode(h, "host")?, Some(p)),
            None => (percent_decode(hostport, "host")?, None),
        }
    };
    if !host.is_empty() {
        config = config.host(&host);
    }
    if let Some(port) = port {
        config.port = parse_port(port)?;
    }
    if let Some(db) = path.filter(|p| !p.is_empty()) {
        config.database = Some(percent_decode(db, "database name")?);
    }

    let mut ssl_mode = None;
    let mut ssl_ca = None;
    for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').ok_or_else(|| {
            Error::config(format!(
                "the URL parameter {pair:?} has no value; write {pair}=value"
            ))
        })?;
        let value = percent_decode(value, key)?;
        match key {
            "ssl-mode" => ssl_mode = Some(value.to_ascii_uppercase()),
            "ssl-ca" => ssl_ca = Some(value),
            "socket" => {
                if !is_socket_path(&value) {
                    return Err(Error::config(format!(
                        "socket={value} is not an absolute path to the server's socket file"
                    )));
                }
                config = config.host(&value);
            }
            "server-public-key-path" => {
                let pem = giong::companion::read_granted(value.as_ref()).map_err(|e| {
                    Error::io(
                        ErrorKind::Config,
                        format!("cannot read server-public-key-path {value:?}"),
                        e,
                    )
                })?;
                config.server_public_key = Some(pem.into());
            }
            "application-name" => config.application_name = Some(value),
            "connect-timeout" => {
                let secs: u64 = value.parse().ok().filter(|&s| s > 0).ok_or_else(|| {
                    Error::config(format!(
                        "connect-timeout={value} is not a whole number of seconds above zero"
                    ))
                })?;
                config.connect_timeout = Duration::from_secs(secs);
            }
            other => {
                return Err(Error::config(format!(
                    "the URL parameter {other:?} is not supported; the supported ones are \
                     ssl-mode, ssl-ca, socket, server-public-key-path, connect-timeout and \
                     application-name"
                )))
            }
        }
    }

    let chain_only = |mode: &str| -> Result<Tls, Error> {
        let Some(path) = ssl_ca.as_deref() else {
            return Err(Error::config(format!(
                "ssl-mode={mode} checks the server's certificate against the authority in ssl-ca \
                 and not against the host name, so it needs ssl-ca=/path/ca.pem (the server's own \
                 ca.pem for the certificates MySQL generates); use ssl-mode=VERIFY_IDENTITY to \
                 check the certificate against the machine's authorities and the host name"
            )));
        };
        let pem = giong::companion::read_granted(path.as_ref())
            .map_err(|e| Error::io(ErrorKind::Config, format!("cannot read ssl-ca {path:?}"), e))?;
        Tls::verify_ca(&pem)
    };
    let verify = || -> Result<Tls, Error> {
        match ssl_ca.as_deref() {
            None => Ok(Tls::Verify(TlsConnector::with_system_roots().map_err(
                |e| {
                    Error::io(
                        ErrorKind::Config,
                        "cannot load the machine's certificate authorities for ssl-mode",
                        e,
                    )
                },
            )?)),
            Some(path) => {
                let pem = giong::companion::read_granted(path.as_ref()).map_err(|e| {
                    Error::io(ErrorKind::Config, format!("cannot read ssl-ca {path:?}"), e)
                })?;
                let connector = TlsConnector::with_root_pem(&pem).map_err(|e| {
                    Error::io(
                        ErrorKind::Config,
                        format!("ssl-ca {path:?} holds no usable certificate"),
                        e,
                    )
                })?;
                Ok(Tls::Verify(connector))
            }
        }
    };
    match ssl_mode.as_deref() {
        None if ssl_ca.is_some() => config.tls = Some(verify()?),
        None => {}
        Some("DISABLED") => config.tls = Some(Tls::Disable),
        Some("VERIFY_IDENTITY") => config.tls = Some(verify()?),
        Some("VERIFY_CA") => config.tls = Some(chain_only("VERIFY_CA")?),
        // As in MySQL's own client, a given authority makes REQUIRED check
        // the chain; without one, checking nothing would let anyone on the
        // path pose as the server, so the certificate is checked in full.
        Some("REQUIRED") if ssl_ca.is_some() => config.tls = Some(chain_only("REQUIRED")?),
        Some("REQUIRED") => config.tls = Some(verify()?),
        Some("PREFERRED") => {
            return Err(Error::config(
                "ssl-mode=PREFERRED would silently connect without encryption when TLS fails; \
                 use ssl-mode=VERIFY_IDENTITY to require TLS, or ssl-mode=DISABLED on a trusted \
                 network",
            ))
        }
        Some(other) => {
            return Err(Error::config(format!(
                "ssl-mode={other} is not a known mode; use DISABLED, REQUIRED, VERIFY_CA or \
                 VERIFY_IDENTITY"
            )))
        }
    }
    Ok(config)
}

fn parse_port(port: &str) -> Result<u16, Error> {
    port.parse().ok().filter(|&p| p != 0).ok_or_else(|| {
        Error::config(format!(
            "the port {port:?} in the URL is not a number from 1 to 65535"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::Server;

    #[test]
    fn a_full_url_is_read() {
        let c = Config::from_url(
            "mysql://app%40corp:p%3Ass%40w@db.internal:3307/shop%20db?application-name=api&connect-timeout=3&ssl-mode=disabled",
        )
        .unwrap();
        assert_eq!(c.host, Host::Tcp("db.internal".into()));
        assert_eq!(c.port, 3307);
        assert_eq!(c.user.as_deref(), Some("app@corp"));
        assert_eq!(c.password.as_deref(), Some("p:ss@w"));
        assert_eq!(c.database.as_deref(), Some("shop db"));
        assert_eq!(c.application_name.as_deref(), Some("api"));
        assert_eq!(c.connect_timeout, Duration::from_secs(3));
        assert!(c.tls_connector().unwrap().is_none());
        assert!(!format!("{c:?}").contains("p:ss@w"));
    }

    /// The authorities may not load at the first connection: the process is
    /// out of descriptors, say. That was the answer for every connection of a
    /// pool from then on. In a child process of its own, for the variable that
    /// says where they are.
    #[test]
    fn authorities_that_did_not_load_are_looked_for_again() {
        const CHILD: &str = "GIONG_MYSQL_ROOTS_CHILD";
        let Some(file) = std::env::var_os(CHILD) else {
            let dir =
                std::env::temp_dir().join(format!("giong-mysql-roots-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("roots.pem");
            let name = "config::tests::authorities_that_did_not_load_are_looked_for_again";
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture", "--test-threads=1"])
                .env(CHILD, &file)
                .env("SSL_CERT_FILE", &file)
                .env_remove("SSL_CERT_DIR")
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{}\n{stdout}\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        };
        let config = Config::from_url("mysql://u@db.internal/shop").unwrap();
        // As each connection of a pool has one.
        let same = config.clone();
        let e = config.tls_connector().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Config);
        assert!(e.to_string().contains("roots.pem"), "{e}");
        let ca = rcgen::generate_simple_self_signed(vec!["db.internal".to_owned()]).unwrap();
        std::fs::write(&file, ca.cert.pem()).unwrap();
        for config in [&config, &same] {
            assert!(config.tls_connector().unwrap().is_some());
        }
        // Loaded, they are kept.
        std::fs::remove_file(&file).unwrap();
        for config in [&config, &same, &config.clone()] {
            assert!(config.tls_connector().unwrap().is_some());
        }
    }

    /// On Windows a path with a drive letter names a socket too.
    #[cfg(windows)]
    #[test]
    fn windows_paths_are_sockets() {
        let c = Config::new().host(r"C:\mysql\mysql.sock");
        assert_eq!(c.host, Host::Unix(r"C:\mysql\mysql.sock".into()));
    }

    #[test]
    fn hosts_can_be_ipv6_or_sockets() {
        let c = Config::from_url("mysql://u@[::1]:3307").unwrap();
        assert_eq!(c.host, Host::Tcp("::1".into()));
        assert_eq!(c.target(), "[::1]:3307");
        assert!(c.is_local());

        let c = Config::from_url("mysql://u@/shop?socket=/var/run/mysqld/mysqld.sock").unwrap();
        assert_eq!(c.host, Host::Unix("/var/run/mysqld/mysqld.sock".into()));
        assert_eq!(c.target(), "/var/run/mysqld/mysqld.sock");
        let c = Config::from_url("mysql://u@%2Ftmp%2Fmysql.sock/shop").unwrap();
        assert_eq!(c.host, Host::Unix("/tmp/mysql.sock".into()));
    }

    #[test]
    fn tls_is_on_for_remote_hosts_unless_disabled() {
        assert!(Config::new()
            .host("127.0.0.1")
            .tls_connector()
            .unwrap()
            .is_none());
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let connector = TlsConnector::with_root_pem(cert.cert.pem().as_bytes()).unwrap();
        let unix = Config::new()
            .host("/tmp/mysql.sock")
            .tls(Tls::Verify(connector.clone()));
        assert!(unix.tls_connector().unwrap().is_none());
        let local = Config::new().host("127.0.0.1").tls(Tls::Verify(connector));
        assert!(local.tls_connector().unwrap().is_some());
        assert!(Config::new()
            .host("10.1.2.3")
            .tls(Tls::Disable)
            .tls_connector()
            .unwrap()
            .is_none());
        if let Ok(Some(_)) = Config::new().host("db.example.com").tls_connector() {
        } else {
            panic!("expected TLS for a remote host");
        }
    }

    #[test]
    fn bad_urls_say_what_is_wrong() {
        let err = |url: &str| Config::from_url(url).unwrap_err().to_string();
        assert!(err("postgres://x").contains("mysql://"));
        assert!(err("mysql://u@h/db?ssl-mode=PREFERRED").contains("silently"));
        assert!(err("mysql://u@h/db?ssl-mode=bogus").contains("not a known mode"));
        assert!(err("mysql://u@h/db?sslmode=disable").contains("not supported"));
        assert!(err("mysql://u@h:99999/db").contains("1 to 65535"));
        assert!(err("mysql://u@h1,h2/db").contains("several hosts"));
        assert!(err("mysql://u@[::1/db").contains("closing"));
        assert!(err("mysql://u:%zz@h/db").contains("%25"));
        // A sign is not a hex digit (u8::from_str_radix takes "+5").
        assert!(err("mysql://u:%+5@h/db").contains("%25"));
        assert!(err("mysql://u@h/db?connect-timeout=0").contains("above zero"));
        assert!(err("mysql://u@h/db?ssl-ca=/nonexistent/ca.pem").contains("cannot read"));
        assert!(err("mysql://u@h/db?socket=relative.sock").contains("absolute"));
        assert!(err("mysql://u@h/db?flag").contains("no value"));
    }

    /// `Duration::MAX` ("no limit") is sent as the longest each server
    /// takes, not as a number no server accepts (issue #298).
    #[test]
    fn an_unbounded_statement_timeout_is_sent_as_the_servers_maximum() {
        let c = Config::new().statement_timeout(Duration::MAX);
        let mysql = c.session_sql(Server::MySql).unwrap();
        assert!(
            mysql.contains("max_execution_time = 4294967295, lock_wait_timeout = 31536000,"),
            "{mysql}"
        );
        let mariadb = c.session_sql(Server::MariaDb).unwrap();
        assert!(
            mariadb.contains("max_statement_time = 31536000.000000, lock_wait_timeout = 31536000,"),
            "{mariadb}"
        );
    }

    #[test]
    fn session_variables_are_checked() {
        let c = Config::new()
            .statement_timeout(Duration::from_micros(2500))
            .session_variable("sql_mode", "'STRICT_ALL_TABLES'");
        assert_eq!(
            c.session_sql(Server::MySql).unwrap(),
            "SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci, time_zone = '+00:00', \
             max_execution_time = 3, lock_wait_timeout = 1, autocommit = 1, \
             session_track_state_change = ON, SESSION sql_mode = 'STRICT_ALL_TABLES'"
        );
        let c = c.statement_timeout(Duration::from_millis(2500));
        assert_eq!(
            c.session_sql(Server::MariaDb).unwrap(),
            "SET NAMES utf8mb4, time_zone = '+00:00', max_statement_time = 2.500000, \
             lock_wait_timeout = 3, autocommit = 1, session_track_state_change = ON, SESSION \
             sql_mode = 'STRICT_ALL_TABLES'"
        );
        let bad = Config::new().session_variable("a; DROP TABLE x", "1");
        assert!(bad
            .session_sql(Server::MySql)
            .unwrap_err()
            .to_string()
            .contains("identifier"));
        for name in [
            "time_zone",
            "MAX_EXECUTION_TIME",
            "max_statement_time",
            "autocommit",
            "character_set_results",
            "collation_connection",
            "session_track_state_change",
        ] {
            let c = Config::new().session_variable(name, "1");
            let e = c.session_sql(Server::MySql).unwrap_err().to_string();
            assert!(e.contains("Leave it out"), "{name}: {e}");
        }
        // A value is one expression: it cannot set a refused variable after
        // a comma, end the SET or comment out the rest.
        for value in [
            "'', autocommit = 0",
            "1; SET autocommit = 0",
            "1 -- x",
            "1 # x",
            "1 /* x */",
            "'a\\', autocommit = 0 -- '",
            "'open",
            "(1",
            "1)",
            "",
        ] {
            let c = Config::new().session_variable("sql_mode", value);
            let e = c.session_sql(Server::MySql).unwrap_err().to_string();
            assert!(e.contains("one SQL expression"), "{value:?}: {e}");
        }
        for value in [
            "'STRICT_ALL_TABLES,NO_ZERO_DATE'",
            "CONCAT(@@sql_mode, ',STRICT_ALL_TABLES')",
            "'it''s'",
            "`x`",
            "5",
            "@@GLOBAL.sql_mode",
        ] {
            let c = Config::new().session_variable("sql_mode", value);
            assert!(c.session_sql(Server::MySql).is_ok(), "{value:?}");
        }
        let lock = Config::new().session_variable("lock_wait_timeout", "5");
        assert!(lock.session_sql(Server::MySql).is_ok());
        assert_eq!(
            Config::new()
                .statement_timeout(Duration::ZERO)
                .statement_timeout,
            Duration::from_millis(1)
        );
    }
    #[test]
    fn a_password_cut_by_an_unescaped_slash_or_question_mark_is_never_quoted() {
        for url in [
            "mysql://app:s3cr/et@db/x",
            "mysql://app:pa?ss@db/x",
            "mysql://app:se:cr/et@db/x",
            "mysql://app:pa?ss=1@db",
            "mysql://app:pa%zz/ss@db",
            // Read without an error, these would connect to the host "app"
            // with a piece of the password as the port and the rest, with
            // the real host, as the database name.
            "mysql://app:12/34@db/x",
            "mysql://app:p@ss/word@db/x",
        ] {
            let e = Config::from_url(url).unwrap_err().to_string();
            assert!(e.contains("percent-encode"), "{url}: {e}");
            for piece in ["s3cr", "et", "pa", "ss", "cr", "zz", "12", "34", "word"] {
                assert!(!e.contains(&format!("\"{piece}")), "{url}: {e}");
                assert!(!e.contains(&format!("{piece}\"")), "{url}: {e}");
            }
        }
        // An @ in a parameter is fine when the URL reads.
        let c = Config::from_url("mysql://db/x?application-name=me@here").unwrap();
        assert_eq!(c.application_name.as_deref(), Some("me@here"));
        // Encoded, the same passwords work, and so does an @ in the
        // database name.
        let c = Config::from_url("mysql://app:s3cr%2Fet@db/x%40y").unwrap();
        assert_eq!(c.password.as_deref(), Some("s3cr/et"));
        assert_eq!(c.target(), "db:3306");
        assert_eq!(c.database.as_deref(), Some("x@y"));
    }

    /// A file a URL names is read under the grant of the code that parses
    /// it: also when the name is a link out of a granted directory.
    #[cfg(all(feature = "unstable-grants", unix))]
    #[test]
    fn a_file_in_a_url_needs_a_grant() {
        use giong::error::Code;
        use giong::grant::{Access, Grant};
        let base = std::env::temp_dir().join(format!("giong-mysql-url-{}", std::process::id()));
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
            let url = |file: &std::path::Path| format!("mysql://u@h/db?ssl-ca={}", file.display());
            named_only(
                url(&dir.join("in.pem")),
                url(&dir.join("link.pem")),
                url(&other),
            );
            let url = |file: &std::path::Path| {
                format!(
                    "mysql://u@h/db?ssl-mode=VERIFY_CA&ssl-ca={}",
                    file.display()
                )
            };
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
