//! Where to connect and how.

use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
#[cfg(feature = "tls")]
use std::sync::OnceLock;
use std::time::Duration;

use crate::secret::Wiped;
#[cfg(feature = "tls")]
use giong_tls::TlsConnector;

use crate::auth::KeyCache;
use crate::error::Error;
#[cfg(feature = "tls")]
use crate::error::ErrorKind;

/// A way for the server to check who connects, for
/// [`Config::require_auth`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AuthMethod {
    /// No check at all: the server lets the connection in without asking
    /// for anything (`trust` in `pg_hba.conf`, or peer authentication on a
    /// Unix socket).
    None,
    /// The password in clear text (`password`).
    Password,
    /// The MD5 challenge (`md5`), which an eavesdropper can attack offline.
    Md5,
    /// SCRAM-SHA-256 (`scram-sha-256`).
    ScramSha256,
}

impl AuthMethod {
    /// The method's name in libpq's `require_auth` and in `pg_hba.conf`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            AuthMethod::None => "none",
            AuthMethod::Password => "password",
            AuthMethod::Md5 => "md5",
            AuthMethod::ScramSha256 => "scram-sha-256",
        }
    }
}

/// How the connection is encrypted.
///
/// Non-exhaustive, so that other ways to check a server (pinning a
/// certificate, say) can be added without breaking a `match`.
///
/// `Verify` needs the `tls` feature (on by default); without
/// it, `Disable` is the only variant.
#[derive(Clone)]
#[non_exhaustive]
pub enum Tls {
    /// No TLS. Use it only on a network you trust: anyone on the path can
    /// read and change what is sent, though not a SCRAM password.
    Disable,
    /// TLS, checking the server's certificate with this connector: against
    /// its trusted authorities, and against the host name the client connects
    /// to. The connection fails if the server does not support TLS.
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

/// Which server of several a connection must reach, for
/// [`Config::target_session_attrs`]: libpq's `target_session_attrs`.
///
/// Non-exhaustive, so that more kinds of server can be added without
/// breaking a `match`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum TargetSessionAttrs {
    /// Any server that lets the client in: the first host that answers.
    #[default]
    Any,
    /// A server where the session can write: not a standby, and
    /// `default_transaction_read_only` off.
    ReadWrite,
    /// A server where the session cannot write: a standby, or
    /// `default_transaction_read_only` on.
    ReadOnly,
    /// A server that is not a standby (not in recovery).
    Primary,
    /// A standby (in recovery).
    Standby,
    /// A standby if one of the hosts is, otherwise any server.
    PreferStandby,
}

impl TargetSessionAttrs {
    /// The name in libpq's `target_session_attrs`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            TargetSessionAttrs::Any => "any",
            TargetSessionAttrs::ReadWrite => "read-write",
            TargetSessionAttrs::ReadOnly => "read-only",
            TargetSessionAttrs::Primary => "primary",
            TargetSessionAttrs::Standby => "standby",
            TargetSessionAttrs::PreferStandby => "prefer-standby",
        }
    }

    fn parse(name: &str) -> Result<Self, Error> {
        let all = [
            TargetSessionAttrs::Any,
            TargetSessionAttrs::ReadWrite,
            TargetSessionAttrs::ReadOnly,
            TargetSessionAttrs::Primary,
            TargetSessionAttrs::Standby,
            TargetSessionAttrs::PreferStandby,
        ];
        all.into_iter().find(|a| a.name() == name).ok_or_else(|| {
            Error::config(format!(
                "target_session_attrs={name} is not known; use any, read-write, read-only, \
                 primary, standby or prefer-standby"
            ))
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Host {
    /// A DNS name or an IP address.
    Tcp(String),
    /// The directory holding the server's Unix socket.
    Unix(PathBuf),
}

/// A password, wiped from memory when dropped (and so in each clone of a
/// [`Config`] as it goes).
#[derive(Clone)]
pub(crate) struct Password(Wiped<String>);

impl Password {
    pub(crate) fn new(password: &str) -> Self {
        Self(Wiped::new(password.to_owned()))
    }
}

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
/// use giong_postgres::Config;
///
/// # #[cfg(feature = "tls")] // sslmode=verify-full needs it
/// let config = Config::from_url("postgres://app:secret@db.internal:5432/shop?sslmode=verify-full")?;
///
/// let same_place = Config::new()
///     .host("db.internal")
///     .user("app")
///     .password("secret")
///     .database("shop")
///     .statement_timeout(Duration::from_secs(5));
/// # Ok::<_, giong_postgres::Error>(())
/// ```
///
/// Every limit has a finite default, documented on its setter: a connection
/// never waits forever, and a result never grows without bound.
///
/// **TLS.** Unless [`tls`](Self::tls) or `sslmode` says otherwise, a TCP
/// connection to anything but a loopback address uses TLS and checks the
/// server's certificate against the certificate authorities installed on the
/// machine; connections over a Unix socket or to a loopback address do not
/// use TLS.
///
/// Without the `tls` feature (on by default), no connection uses TLS: one
/// that would (a remote host without `sslmode=disable` or
/// [`Tls::Disable`], or `sslmode=require`, `verify-ca`, `verify-full` or
/// `sslrootcert` in a URL) fails with [`ErrorKind::Config`](crate::ErrorKind::Config)
/// (`GIONG-E3001`), which names the feature. `sslmode=prefer` and `allow`
/// are refused with or without it.
#[derive(Clone)]
pub struct Config {
    pub(crate) host: Host,
    pub(crate) port: u16,
    /// More servers, tried in order after `host` (`fallback_host`).
    pub(crate) fallback: Vec<(Host, u16)>,
    pub(crate) target_session_attrs: TargetSessionAttrs,
    pub(crate) user: Option<String>,
    pub(crate) password: Option<Password>,
    /// The password as a capability grant's secret, revealed only to a
    /// server it is bound to (`password_secret`).
    #[cfg(feature = "unstable-grants")]
    pub(crate) password_secret: Option<giong::grant::SecretRef>,
    pub(crate) dbname: Option<String>,
    pub(crate) application_name: Option<String>,
    pub(crate) params: Vec<(String, String)>,
    tls: Option<Tls>,
    #[cfg(feature = "tls")]
    system_roots: Arc<OnceLock<TlsConnector>>,
    /// The authentication methods the server may use; any when `None`.
    pub(crate) require_auth: Option<Vec<AuthMethod>>,
    /// SCRAM keys derived for this config's password, shared by its clones.
    pub(crate) scram_keys: Arc<KeyCache>,
    pub(crate) connect_timeout: Duration,
    pub(crate) statement_timeout: Option<Duration>,
    pub(crate) max_result_size: usize,
    pub(crate) statement_cache: usize,
    pub(crate) batch_reads: bool,
    pub(crate) gather_answers: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

/// A host as [`Config::host`] takes it.
fn host_of(host: &str) -> Host {
    if is_socket_path(host) {
        Host::Unix(PathBuf::from(host))
    } else {
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        Host::Tcp(host.to_owned())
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
    /// `db.internal:5432/app`.
    pub(crate) fn describe(&self) -> String {
        let server = match &self.host {
            Host::Tcp(host) if host.contains(':') => format!("[{host}]:{}", self.port),
            Host::Tcp(host) => format!("{host}:{}", self.port),
            Host::Unix(dir) => format!("{}/.s.PGSQL.{}", dir.display(), self.port),
        };
        match &self.dbname {
            Some(db) => format!("{server}/{db}"),
            None => server,
        }
    }

    /// Settings for `localhost:5432`, with no user yet and the default
    /// limits.
    pub fn new() -> Self {
        Self {
            host: Host::Tcp("localhost".to_owned()),
            port: 5432,
            fallback: Vec::new(),
            target_session_attrs: TargetSessionAttrs::Any,
            user: None,
            password: None,
            #[cfg(feature = "unstable-grants")]
            password_secret: None,
            dbname: None,
            application_name: None,
            params: Vec::new(),
            tls: None,
            #[cfg(feature = "tls")]
            system_roots: Arc::new(OnceLock::new()),
            require_auth: None,
            scram_keys: Arc::default(),
            connect_timeout: Duration::from_secs(10),
            statement_timeout: Some(Duration::from_secs(30)),
            max_result_size: 64 << 20,
            statement_cache: 256,
            batch_reads: false,
            gather_answers: false,
        }
    }

    /// The server's host: a DNS name, an IP address, or the absolute path of
    /// the directory holding its Unix socket (such as
    /// `/var/run/postgresql`, or on Windows `C:\pgsql\run`: PostgreSQL 13
    /// and later listen on Unix sockets there too).
    pub fn host(mut self, host: &str) -> Self {
        self.host = host_of(host);
        self
    }

    /// Adds a server to try when the ones before it (the [`host`](Self::host)
    /// and earlier fallback hosts) cannot be reached, refuse the login, or
    /// are not the kind [`target_session_attrs`](Self::target_session_attrs)
    /// asks for: a standby and its primary, say. `host` is written as for
    /// [`host`](Self::host).
    ///
    /// ```
    /// use giong_postgres::{Config, TargetSessionAttrs};
    ///
    /// let config = Config::new()
    ///     .host("db-a.internal")
    ///     .fallback_host("db-b.internal", 5432)
    ///     .target_session_attrs(TargetSessionAttrs::ReadWrite);
    /// // The same, as a URL:
    /// let same = Config::from_url(
    ///     "postgres://app@db-a.internal,db-b.internal/shop?target_session_attrs=read-write",
    /// )?;
    /// # Ok::<_, giong_postgres::Error>(())
    /// ```
    ///
    /// Each connection tries the hosts in order, each within the
    /// [connect timeout](Self::connect_timeout), and uses the first that
    /// fits; when none does, the error names every host and why it was not
    /// used. Cancel requests go to the host the connection reached. A
    /// [`Pool`](crate::Pool) opens each new connection this way, so after a
    /// failover the connections that replace broken ones reach the new
    /// primary. With one host and the default `target_session_attrs`,
    /// connecting is as it always was.
    pub fn fallback_host(mut self, host: &str, port: u16) -> Self {
        self.fallback.push((host_of(host), port));
        self
    }

    /// Which kind of server a connection must reach, among the
    /// [fallback hosts](Self::fallback_host): [`TargetSessionAttrs::Any`]
    /// by default, the first that lets the client in.
    ///
    /// The kind is read from what the server reports when the connection
    /// opens (`in_hot_standby` and `default_transaction_read_only`, from
    /// PostgreSQL 14); an older server is asked with one query
    /// (`SHOW transaction_read_only`, or `pg_is_in_recovery()`). Kept as
    /// `target_session_attrs` in the URL.
    pub fn target_session_attrs(mut self, attrs: TargetSessionAttrs) -> Self {
        self.target_session_attrs = attrs;
        self
    }

    /// Every server, in the order they are tried.
    pub(crate) fn hosts(&self) -> impl Iterator<Item = (&Host, u16)> {
        std::iter::once((&self.host, self.port)).chain(self.fallback.iter().map(|(h, p)| (h, *p)))
    }

    /// These settings for one of the servers: the fallback hosts gone.
    pub(crate) fn at(&self, host: &Host, port: u16) -> Config {
        Config {
            host: host.clone(),
            port,
            fallback: Vec::new(),
            ..self.clone()
        }
    }

    /// The server's port, 5432 by default. For a Unix socket it picks the
    /// socket file, `.s.PGSQL.<port>`.
    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// The user to log in as. Required.
    pub fn user(mut self, user: &str) -> Self {
        self.user = Some(user.to_owned());
        self
    }

    /// The password, if the server asks for one.
    ///
    /// The copy kept here, and every copy made while logging in, is wiped
    /// from memory when dropped; the string passed in is the caller's.
    pub fn password(mut self, password: &str) -> Self {
        self.password = Some(Password::new(password));
        self.scram_keys = Arc::default();
        self
    }

    /// The password as a capability grant's secret (see
    /// [`giong::grant::secret`]): it is revealed, when the server asks for
    /// it, only if every grant that gave the handle binds the secret to the
    /// server's host and port, and the connection was made to that host by
    /// name (over TLS, with that name as the server's); otherwise logging in
    /// fails with `GIONG-E0054`. A password set with
    /// [`password`](Self::password) is used first.
    #[cfg(feature = "unstable-grants")]
    pub fn password_secret(mut self, secret: giong::grant::SecretRef) -> Self {
        self.password_secret = Some(secret);
        self.scram_keys = Arc::default();
        self
    }

    /// The database; the server uses the user's name when it is not set.
    /// In a URL it is the path, or the `dbname` parameter.
    pub fn database(mut self, database: &str) -> Self {
        self.dbname = Some(database.to_owned());
        self
    }

    /// The name the server shows for this connection in `pg_stat_activity`
    /// and in its logs.
    pub fn application_name(mut self, name: &str) -> Self {
        self.application_name = Some(name.to_owned());
        self
    }

    /// Sets a server setting for the whole session when connecting, such as
    /// `search_path` or `TimeZone`.
    pub fn param(mut self, name: &str, value: &str) -> Self {
        self.params.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Whether and how to use TLS (see [the type's documentation](Self) for
    /// what happens when this is not set).
    pub fn tls(mut self, tls: Tls) -> Self {
        self.tls = Some(tls);
        self
    }

    /// The only authentication methods the server may use; by default, any
    /// this crate supports. Connecting fails with
    /// [`ErrorKind::Auth`](crate::ErrorKind::Auth), before anything is sent
    /// for the password, when the server asks for another method or lets the
    /// connection in without one.
    ///
    /// Without TLS (over a Unix socket, to a loopback address, or with
    /// `sslmode=disable`), nothing proves that the server is the real one: an
    /// impostor can ask for MD5 instead of SCRAM and attack the answer
    /// offline, or let the client in without asking anything.
    /// `require_auth(&[AuthMethod::ScramSha256])` rules that out, since SCRAM
    /// makes the server prove that it knows the password too. In a URL:
    /// `require_auth=scram-sha-256` (a comma-separated list, as in libpq,
    /// without libpq's `!` negations).
    ///
    /// Without `require_auth`, an MD5 password is refused over a connection
    /// to another machine without TLS, as a clear-text one is: its answer
    /// lets anyone who reads it guess the password offline. A list that
    /// names [`AuthMethod::Md5`] allows it.
    pub fn require_auth(mut self, methods: &[AuthMethod]) -> Self {
        self.require_auth = Some(methods.to_vec());
        self
    }

    /// The longest that opening a connection may take, from name resolution
    /// to the end of authentication: 10 seconds by default.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// The longest a statement may run on the server before the server
    /// cancels it: 30 seconds by default.
    ///
    /// It is sent as the session's `statement_timeout` when connecting, so the
    /// server enforces it exactly, and only on the statement that runs too
    /// long (SQLSTATE `57014`). It is rounded up to whole milliseconds and
    /// must be from 1 ms to `i32::MAX` milliseconds (24.8 days): connecting
    /// fails with [`ErrorKind::Config`](crate::ErrorKind::Config) otherwise.
    /// Raise it for the connections that run migrations or reports, rather
    /// than turning it off with `SET`.
    ///
    /// `None` sends nothing, leaving the limit to the server's own setting,
    /// which is no limit unless someone set one. Through a connection pooler
    /// such as PgBouncer, give `None` and set the limit on the role
    /// (`ALTER ROLE app SET statement_timeout = '30s'`): PgBouncer refuses a
    /// connection that sends `statement_timeout`, and its settings that
    /// accept it (`track_extra_parameters`, `ignore_startup_parameters`)
    /// do not pass it on to the server (checked with PgBouncer 1.22).
    pub fn statement_timeout(mut self, timeout: impl Into<Option<Duration>>) -> Self {
        self.statement_timeout = timeout.into();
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

    /// How many prepared statements each connection keeps, 256 by default.
    ///
    /// Every statement is prepared on the server the first time a connection
    /// runs it, and kept, so running it again takes one round trip instead
    /// of two. The least recently used statement is closed when the cache is
    /// full. 0 prepares and closes every statement each time it runs, which
    /// takes two round trips; the statement is still a named one, prepared
    /// in one request and run in the next, so 0 does not make a connection
    /// pooler in transaction mode work: that needs PgBouncer 1.21 or newer
    /// with `max_prepared_statements` above 0, which supports any cache
    /// size.
    pub fn statement_cache_capacity(mut self, statements: usize) -> Self {
        self.statement_cache = statements;
        self
    }

    /// Lets [`Pool`](crate::Pool) send the `SELECT` statements it runs on
    /// its shared connections (`query`, `query_one`, `query_opt`) in batches:
    /// off by default.
    ///
    /// The server sends its answers to the statements before one `Sync`
    /// message in one write, where it otherwise makes a write, and wakes the
    /// client, for each statement; when it is the busy side, it then answers
    /// more statements a second (on PostgreSQL 16, about 50% more one-row
    /// `SELECT`s, measured with pgbench in batches of 16). A batch is the
    /// `SELECT`s that are waiting to be written to one connection when it
    /// writes, at most 16: a statement never waits for others to join it.
    ///
    /// A `SELECT` whose text contains `set_config` runs alone, never in a
    /// batch: the statements of a batch share one transaction, and a
    /// transaction-local setting (`set_config(name, value, true)`, as
    /// row-level security set up per request uses) would apply to the
    /// statements of other tasks after it. The text is matched in any case,
    /// quoted strings and comments included; a false match only costs the
    /// statement its batch. **Do not turn it on if functions that
    /// statements call make such settings** (`set_config(.., true)` or
    /// `SET LOCAL` inside a function): those calls cannot be seen in the
    /// statement's text.
    ///
    /// What changes for a statement in a batch:
    ///
    /// * It runs in one transaction with the others, made read-only first
    ///   (`set_config('transaction_read_only', 'on', true)`). A `SELECT`
    ///   that writes (one that calls a function that writes, or takes a row
    ///   lock with `FOR UPDATE`) fails with the server's `25006` and is sent
    ///   again on its own, where it runs as it would without batches; it is
    ///   not batched again on that connection.
    /// * When a statement in a batch fails, or the batch's commit does (a
    ///   deferred constraint on a temporary table, say), the batch's
    ///   transaction is rolled back: the statement that failed fails, and
    ///   every other statement of the batch is sent again, on its own,
    ///   whether it had run (what it did was rolled back) or the server had
    ///   skipped it. What a transaction's rollback does not undo happens
    ///   twice then: a sequence advanced by `nextval` (allowed on temporary
    ///   sequences) is advanced again, and a session-level advisory lock
    ///   (`pg_advisory_lock`, `pg_try_advisory_lock`) is taken twice, so one
    ///   unlock leaves it held. One statement that fails on its input (a bad
    ///   `$1::int4`, say) also makes up to 15 statements before it run
    ///   again: bounded, but more work for a database that is the limit.
    /// * Its answer arrives when the batch ends, once its commit is known:
    ///   a statement waits for up to 15 others that were written after it.
    ///   They run one after another on the server either way, so this is
    ///   added only to the statements early in a batch; keep slow statements
    ///   and fast ones in different pools when that matters.
    /// * `now()` and `transaction_timestamp()` give the time the batch
    ///   started, and a transaction-scoped advisory lock is held until the
    ///   batch ends.
    /// * The locks its statements take are held until the batch ends, so a
    ///   statement of a batch waits at most 50 ms for a lock: past that, or
    ///   when it fails with a deadlock (`40P01`) or a serialization failure
    ///   (`40001`), the batch is rolled back and the statement is sent
    ///   again alone, where it waits as it would without batches (a
    ///   `lock_timeout` shorter than 50 ms then applies to that run). Without
    ///   that, a batch could deadlock with a transaction that the same
    ///   statements one by one never would (a migration that locks two
    ///   tables the batch reads), and the server would roll one of them
    ///   back.
    pub fn batch_reads(mut self, batch: bool) -> Self {
        self.batch_reads = batch;
        self
    }

    /// Lets answers gather before the client reads them, on a connection
    /// that many tasks share: off by default.
    ///
    /// The server writes its answer to each statement as soon as it has it.
    /// A client that reads each one as it comes is usually asleep when the
    /// next comes, so the server wakes it for every statement; on a virtual
    /// machine that wake-up is a cross-CPU interrupt, and on one connection
    /// shared by many tasks the server can spend more time in it than in the
    /// statements. With this on, while the server still owes the connection
    /// two answers or more, its reader lets other tasks run for 20 µs before
    /// it reads again: the tasks that its last answers woke send their next
    /// statements in one write, and the answers that come meanwhile are read
    /// together, waking nobody. When those waits bring fewer than two
    /// answers four times in a row, the reader stops waiting for a while
    /// (16 reads, doubling each time up to 1024), so a connection with one
    /// statement at a time in flight, or slow statements, reads at once.
    ///
    /// What it costs: those 20 µs are spent on the client's CPU, polling
    /// rather than sleeping. On a connection busy enough to have answers
    /// owed, the client's core is kept busy, as Bun's driver keeps its own.
    /// Measured on 4 vCPUs (PostgreSQL 16 on 3 cores, the client on the
    /// fourth, one shared connection, `bench/results/postgres-gather/`):
    /// one-row `SELECT`s from 64 tasks go from 52k to 184k a second and the
    /// server's CPU per statement drops to a quarter; with 8 or more tasks
    /// the client's CPU per statement drops too, with 4 tasks it rises by a
    /// quarter to a third. 100-row reads and inserts stay within about 10%
    /// either way. Turn it on when one connection (a
    /// [`Client`](crate::Client) shared by many tasks, or a small
    /// [`Pool`](crate::Pool)) is the limit and the client has a core to
    /// spare; leave it off when the client's CPU matters more than the
    /// database's throughput.
    ///
    /// Statements, their results and their order do not change.
    pub fn gather_answers(mut self, gather: bool) -> Self {
        self.gather_answers = gather;
        self
    }

    /// Reads a connection URL:
    ///
    /// ```text
    /// postgres://user:password@host:port/dbname?param=value&...
    /// ```
    ///
    /// `postgresql://` works too. User, password and database are
    /// percent-decoded. The host can be an IPv6 address in brackets, or, as
    /// with libpq, empty with the socket directory in a `host` parameter:
    /// `postgres:///shop?host=/var/run/postgresql`.
    ///
    /// The parameters understood are `sslmode`, `sslrootcert`, `host`,
    /// `port`, `user`, `password`, `dbname`, `application_name`,
    /// `connect_timeout` (seconds) and `require_auth` (see
    /// [`require_auth`](Self::require_auth)); any other is an error rather
    /// than being ignored. `sslmode` is `disable`, or `require`, `verify-ca` or
    /// `verify-full`, which all check the certificate and the host name
    /// (stricter than libpq, which checks nothing for `require`).
    /// `sslrootcert` is a PEM file of authorities to trust instead of the
    /// machine's, or `system`.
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

    /// The URL this config was read from, or would be, without the password,
    /// for messages.
    pub(crate) fn target(&self) -> String {
        match &self.host {
            Host::Tcp(h) if h.contains(':') => format!("[{h}]:{}", self.port),
            Host::Tcp(h) => format!("{h}:{}", self.port),
            Host::Unix(dir) => self.socket_path(dir).display().to_string(),
        }
    }

    pub(crate) fn socket_path(&self, dir: &Path) -> PathBuf {
        dir.join(format!(".s.PGSQL.{}", self.port))
    }

    /// The same settings without the password, for cancel requests, which
    /// do not authenticate.
    pub(crate) fn without_password(&self) -> Config {
        Config {
            password: None,
            #[cfg(feature = "unstable-grants")]
            password_secret: None,
            // The cached SCRAM keys would log in as well as the password.
            scram_keys: Arc::default(),
            ..self.clone()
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
    /// if a connection to one of the servers, which may come after it, would.
    #[cfg(feature = "tls")]
    pub(crate) fn keep_system_roots(&self) {
        let remote = || {
            self.hosts()
                .any(|(host, port)| !self.at(host, port).is_local())
        };
        if self.tls.is_none() && remote() {
            giong_tls::keep_system_roots();
        }
    }

    /// Trusts the machine's certificate authorities: loaded once for all clones
    /// of this configuration. Only success is kept: what was in the way, such as
    /// no free descriptor, may be gone at the next connection.
    #[cfg(feature = "tls")]
    fn system_tls(&self) -> std::io::Result<TlsConnector> {
        if let Some(connector) = self.system_roots.get() {
            return Ok(connector.clone());
        }
        let loaded = TlsConnector::with_system_roots()?;
        Ok(self.system_roots.get_or_init(|| loaded).clone())
    }

    /// The connector to use, or `None` for no TLS.
    #[cfg(feature = "tls")]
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
                                "; give the server's authority with sslrootcert=/path/ca.pem or \
                                 Config::tls, or add sslmode=disable if the network is trusted"
                            }
                        ),
                    )
                })?;
                Ok(Some(connector))
            }
        }
    }

    /// Without the `tls` feature: `Ok` when this connection goes without
    /// TLS, the error naming the feature when it would need it.
    #[cfg(not(feature = "tls"))]
    pub(crate) fn check_plain(&self) -> Result<(), Error> {
        match (&self.tls, &self.host) {
            (_, Host::Unix(_)) | (Some(Tls::Disable), _) => Ok(()),
            (None, _) if self.is_local() => Ok(()),
            (None, Host::Tcp(host)) => Err(Error::config(format!(
                "a connection to {host} uses TLS (the default for a host that is not this \
                 machine), but giong-postgres was built without its `tls` feature; turn the \
                 feature on (it is on by default: remove default-features = false), or add \
                 sslmode=disable (Config::tls(Tls::Disable)) if the network is trusted"
            ))),
        }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("fallback_hosts", &self.fallback)
            .field("target_session_attrs", &self.target_session_attrs)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<hidden>"))
            .field("dbname", &self.dbname)
            .field("application_name", &self.application_name)
            .field("params", &self.params)
            .field("tls", &self.tls)
            .field("require_auth", &self.require_auth)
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
    let rest = url
        .strip_prefix("postgres://")
        .or_else(|| url.strip_prefix("postgresql://"))
        .ok_or_else(|| {
            Error::config(
                "a connection URL starts with postgres:// or postgresql://, \
                 as in postgres://user:password@host:5432/dbname",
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
    // Several hosts, `h1:5432,h2:5433`, are tried in order (libpq's form).
    let mut hosts = Vec::new();
    for entry in hostport.split(',') {
        hosts.push(parse_host_port(entry)?);
    }
    if let Some(db) = path.filter(|p| !p.is_empty()) {
        config.dbname = Some(percent_decode(db, "database name")?);
    }

    let mut sslmode = None;
    let mut sslrootcert = None;
    let mut host_param = None;
    let mut port_param = None;
    for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').ok_or_else(|| {
            Error::config(format!(
                "the URL parameter {pair:?} has no value; write {pair}=value"
            ))
        })?;
        let value = percent_decode(value, key)?;
        match key {
            "sslmode" => sslmode = Some(value),
            "sslrootcert" => sslrootcert = Some(value),
            "host" => host_param = Some(value),
            "port" => port_param = Some(value),
            "target_session_attrs" => {
                config.target_session_attrs = TargetSessionAttrs::parse(&value)?;
            }
            "user" => config.user = Some(value),
            "password" => config.password = Some(Password(Wiped::new(value))),
            "require_auth" => config.require_auth = Some(parse_auth_methods(&value)?),
            "dbname" => config.dbname = Some(value),
            "application_name" => config.application_name = Some(value),
            "connect_timeout" => {
                let secs: u64 = value.parse().ok().filter(|&s| s > 0).ok_or_else(|| {
                    Error::config(format!(
                        "connect_timeout={value} is not a whole number of seconds above zero"
                    ))
                })?;
                config.connect_timeout = Duration::from_secs(secs);
            }
            other => {
                return Err(Error::config(format!(
                    "the URL parameter {other:?} is not supported; the supported ones are \
                     sslmode, sslrootcert, host, port, user, password, dbname, \
                     application_name, connect_timeout, require_auth and \
                     target_session_attrs"
                )))
            }
        }
    }

    // `host=` and `port=` take the place of the hosts and ports before them,
    // one for each, or one port for every host.
    if let Some(list) = host_param {
        let port = match hosts.as_slice() {
            [(_, port)] => *port,
            _ => None,
        };
        hosts = list.split(',').map(|h| (h.to_owned(), port)).collect();
    }
    if let Some(list) = port_param {
        let ports = list
            .split(',')
            .map(parse_port)
            .collect::<Result<Vec<_>, _>>()?;
        match ports.len() {
            1 => hosts.iter_mut().for_each(|h| h.1 = Some(ports[0])),
            n if n == hosts.len() => hosts.iter_mut().zip(ports).for_each(|(h, p)| h.1 = Some(p)),
            n => {
                return Err(Error::config(format!(
                    "the URL names {} hosts and {n} ports; give one port for every host, or one \
                     for each",
                    hosts.len()
                )))
            }
        }
    }
    if hosts.len() > 1 && hosts.iter().any(|(h, _)| h.is_empty()) {
        return Err(Error::config(
            "the URL's list of hosts has an empty one; write each host, as in \
             postgres://user@db-a:5432,db-b:5432/dbname",
        ));
    }
    let mut hosts = hosts.into_iter();
    if let Some((host, port)) = hosts.next() {
        if !host.is_empty() {
            config = config.host(&host);
        }
        if let Some(port) = port {
            config.port = port;
        }
    }
    for (host, port) in hosts {
        config = config.fallback_host(&host, port.unwrap_or(5432));
    }

    #[cfg(not(feature = "tls"))]
    let verify = || -> Result<Tls, Error> {
        let what = match (&sslmode, &sslrootcert) {
            (Some(mode), _) => format!("sslmode={mode}"),
            (None, _) => "sslrootcert".to_owned(),
        };
        Err(Error::config(format!(
            "{what} asks for TLS, but giong-postgres was built without its `tls` feature; \
             turn the feature on (it is on by default: remove default-features = false), or \
             use sslmode=disable if the network is trusted"
        )))
    };
    #[cfg(feature = "tls")]
    let verify = || -> Result<Tls, Error> {
        match sslrootcert.as_deref() {
            None | Some("system") => Ok(Tls::Verify(TlsConnector::with_system_roots().map_err(
                |e| {
                    Error::io(
                        ErrorKind::Config,
                        "cannot load the machine's certificate authorities for sslmode",
                        e,
                    )
                },
            )?)),
            Some(path) => {
                let pem = giong::companion::read_granted(path.as_ref()).map_err(|e| {
                    Error::io(
                        ErrorKind::Config,
                        format!("cannot read sslrootcert {path:?}"),
                        e,
                    )
                })?;
                let connector = TlsConnector::with_root_pem(&pem).map_err(|e| {
                    Error::io(
                        ErrorKind::Config,
                        format!("sslrootcert {path:?} holds no usable certificate"),
                        e,
                    )
                })?;
                Ok(Tls::Verify(connector))
            }
        }
    };
    match sslmode.as_deref() {
        None if sslrootcert.is_some() => config.tls = Some(verify()?),
        None => {}
        Some("disable") => config.tls = Some(Tls::Disable),
        Some("require" | "verify-ca" | "verify-full") => config.tls = Some(verify()?),
        Some(mode @ ("prefer" | "allow")) => {
            return Err(Error::config(format!(
                "sslmode={mode} would silently connect without encryption when TLS fails; \
                 use sslmode=verify-full to require TLS, or sslmode=disable on a trusted network"
            )))
        }
        Some(other) => {
            return Err(Error::config(format!(
            "sslmode={other} is not a known mode; use disable, require, verify-ca or verify-full"
        )))
        }
    }
    Ok(config)
}

fn parse_auth_methods(list: &str) -> Result<Vec<AuthMethod>, Error> {
    let all = [
        AuthMethod::None,
        AuthMethod::Password,
        AuthMethod::Md5,
        AuthMethod::ScramSha256,
    ];
    list.split(',')
        .map(|name| {
            if name.starts_with('!') {
                return Err(Error::config(format!(
                    "require_auth={list}: giong-postgres takes the methods to allow, not the ones \
                     to refuse (libpq's {name:?}); list the allowed ones, such as \
                     require_auth=scram-sha-256"
                )));
            }
            all.into_iter().find(|m| m.name() == name).ok_or_else(|| {
                Error::config(format!(
                    "require_auth={list}: {name:?} is not a method giong-postgres knows; use \
                     scram-sha-256, md5, password or none, separated by commas"
                ))
            })
        })
        .collect()
}

/// One host of the URL, with its port if it has one: `db:5432`,
/// `[::1]:5433`, `db`, or nothing.
fn parse_host_port(hostport: &str) -> Result<(String, Option<u16>), Error> {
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
    Ok((host, port.map(parse_port).transpose()?))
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

    /// Whether a connection with `c` goes without TLS.
    fn plain(c: &Config) -> bool {
        #[cfg(feature = "tls")]
        return c.tls_connector().unwrap().is_none();
        #[cfg(not(feature = "tls"))]
        return c.check_plain().is_ok();
    }

    /// The authorities may not load at the first connection: the process is
    /// out of descriptors, say. That was the answer for every connection of a
    /// pool from then on. In a child process of its own, for the variable that
    /// says where they are.
    #[cfg(feature = "tls")]
    #[test]
    fn authorities_that_did_not_load_are_looked_for_again() {
        const CHILD: &str = "GIONG_PG_ROOTS_CHILD";
        let Some(file) = std::env::var_os(CHILD) else {
            let dir = std::env::temp_dir().join(format!("giong-pg-roots-{}", std::process::id()));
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
        let config = Config::from_url("postgres://u@db.internal/shop").unwrap();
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

    #[test]
    fn several_hosts_are_tried_in_order() {
        let hosts =
            |c: &Config| -> Vec<(Host, u16)> { c.hosts().map(|(h, p)| (h.clone(), p)).collect() };
        let tcp = |h: &str, p| (Host::Tcp(h.to_owned()), p);
        let c = Config::from_url(
            "postgres://u@db-a:5433,[::1],db-c:6000/shop?target_session_attrs=read-write",
        )
        .unwrap();
        assert_eq!(
            hosts(&c),
            [tcp("db-a", 5433), tcp("::1", 5432), tcp("db-c", 6000)]
        );
        assert_eq!(c.target_session_attrs, TargetSessionAttrs::ReadWrite);
        assert_eq!(c.dbname.as_deref(), Some("shop"));

        let c = Config::from_url("postgres://u@/shop?host=a,b&port=7000").unwrap();
        assert_eq!(hosts(&c), [tcp("a", 7000), tcp("b", 7000)]);
        let c = Config::from_url("postgres://u@/shop?host=a,/run/pg&port=1,2").unwrap();
        assert_eq!(
            hosts(&c),
            [tcp("a", 1), (Host::Unix(PathBuf::from("/run/pg")), 2)]
        );
        // One host, as always.
        let c = Config::from_url("postgres://u@:5433/shop?host=/run/pg").unwrap();
        assert_eq!(hosts(&c), [(Host::Unix(PathBuf::from("/run/pg")), 5433)]);
        let c = Config::from_url("postgres://u@db/shop").unwrap();
        assert_eq!(hosts(&c), [tcp("db", 5432)]);
        assert_eq!(c.target_session_attrs, TargetSessionAttrs::Any);

        let c = Config::new()
            .host("a")
            .fallback_host("b", 5433)
            .target_session_attrs(TargetSessionAttrs::PreferStandby);
        assert_eq!(hosts(&c), [tcp("a", 5432), tcp("b", 5433)]);
        let one = c.at(&Host::Tcp("b".into()), 5433);
        assert_eq!(hosts(&one), [tcp("b", 5433)]);
        assert_eq!(one.target_session_attrs, TargetSessionAttrs::PreferStandby);
    }

    #[test]
    fn clones_of_a_config_share_its_scram_keys_until_the_password_changes() {
        let c = Config::from_url("postgres://app:secret@db.internal/shop").unwrap();
        assert!(Arc::ptr_eq(&c.clone().scram_keys, &c.scram_keys));
        let other = c.clone().password("other");
        assert!(!Arc::ptr_eq(&other.scram_keys, &c.scram_keys));
    }

    #[test]
    fn a_config_without_its_password_keeps_everything_else() {
        let c = Config::from_url("postgres://app:secret@db.internal:6543/shop?sslmode=disable")
            .unwrap();
        let bare = c.without_password();
        assert!(bare.password.is_none());
        assert!(!Arc::ptr_eq(&bare.scram_keys, &c.scram_keys));
        assert_eq!(c.password.as_deref(), Some("secret"));
        assert_eq!((&bare.host, bare.port), (&c.host, c.port));
        assert_eq!(bare.user, c.user);
        assert!(plain(&bare));
    }

    #[test]
    fn a_full_url_is_read() {
        let c = Config::from_url(
            "postgres://app%40corp:p%3Ass%40w@db.internal:6543/shop%20db?application_name=api&connect_timeout=3&sslmode=disable",
        )
        .unwrap();
        assert_eq!(c.host, Host::Tcp("db.internal".into()));
        assert_eq!(c.port, 6543);
        assert_eq!(c.user.as_deref(), Some("app@corp"));
        assert_eq!(c.password.as_deref(), Some("p:ss@w"));
        assert_eq!(c.dbname.as_deref(), Some("shop db"));
        assert_eq!(c.application_name.as_deref(), Some("api"));
        assert_eq!(c.connect_timeout, Duration::from_secs(3));
        assert!(plain(&c));
        assert!(!format!("{c:?}").contains("p:ss@w"));
    }

    /// On Windows a path with a drive letter names a socket directory too.
    #[cfg(windows)]
    #[test]
    fn windows_paths_are_socket_directories() {
        let c = Config::new().host(r"C:\pgsql\run");
        assert_eq!(c.host, Host::Unix(r"C:\pgsql\run".into()));
        let c = Config::new().host("db.internal");
        assert_eq!(c.host, Host::Tcp("db.internal".into()));
    }

    #[test]
    fn hosts_can_be_ipv6_or_sockets() {
        let c = Config::from_url("postgresql://u@[::1]:5433").unwrap();
        assert_eq!(c.host, Host::Tcp("::1".into()));
        assert_eq!(c.port, 5433);
        assert_eq!(c.target(), "[::1]:5433");
        assert!(c.is_local());

        let c = Config::from_url("postgres:///shop?host=/var/run/postgresql&user=u").unwrap();
        assert_eq!(c.host, Host::Unix("/var/run/postgresql".into()));
        // The socket file's path, joined as the system joins paths.
        let socket = std::path::Path::new("/var/run/postgresql").join(".s.PGSQL.5432");
        assert_eq!(c.target(), socket.display().to_string());
        let c = Config::from_url("postgres://u@%2Ftmp/shop").unwrap();
        assert_eq!(c.host, Host::Unix("/tmp".into()));
    }

    #[cfg(feature = "tls")]
    #[test]
    fn tls_is_on_for_remote_hosts_unless_disabled() {
        assert!(Config::new()
            .host("127.0.0.1")
            .tls_connector()
            .unwrap()
            .is_none());
        assert!(Config::new()
            .host("localhost")
            .tls_connector()
            .unwrap()
            .is_none());
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let connector = TlsConnector::with_root_pem(cert.cert.pem().as_bytes()).unwrap();
        let unix = Config::new()
            .host("/tmp")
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
        // The machine's authorities: present here, so TLS is on.
        if let Ok(Some(_)) = Config::new().host("db.example.com").tls_connector() {
        } else {
            panic!("expected TLS for a remote host");
        }
    }

    #[test]
    fn bad_urls_say_what_is_wrong() {
        let err = |url: &str| Config::from_url(url).unwrap_err().to_string();
        assert!(err("mysql://x").contains("postgres://"));
        assert!(err("postgres://u@h/db?sslmode=prefer").contains("silently"));
        assert!(err("postgres://u@h/db?sslmode=bogus").contains("not a known mode"));
        assert!(err("postgres://u@h/db?sslcert=x").contains("not supported"));
        assert!(err("postgres://u@h:99999/db").contains("1 to 65535"));
        assert!(err("postgres://u@h1,,h2/db").contains("empty one"));
        assert!(err("postgres://u@h1,h2/db?port=1,2,3").contains("2 hosts and 3 ports"));
        assert!(err("postgres://u@h/db?target_session_attrs=writer").contains("read-write"));
        assert!(err("postgres://u@[::1/db").contains("closing"));
        assert!(err("postgres://u:%zz@h/db").contains("%25"));
        // A sign is not a hex digit (u8::from_str_radix takes "+5").
        assert!(err("postgres://u:%+5@h/db").contains("%25"));
        assert!(err("postgres://u@h/db?connect_timeout=0").contains("above zero"));
        #[cfg(feature = "tls")]
        assert!(err("postgres://u@h/db?sslrootcert=/nonexistent/ca.pem").contains("cannot read"));
        assert!(err("postgres://u@h/db?flag").contains("no value"));
    }

    /// Without the `tls` feature, what would need TLS fails with
    /// GIONG-E3001 naming the feature; the rest goes in plain text.
    #[cfg(not(feature = "tls"))]
    #[test]
    fn without_the_tls_feature_what_needs_tls_names_the_feature() {
        use crate::ErrorKind;
        use giong::error::Code;
        let needs = |e: Error| {
            assert_eq!(e.kind(), ErrorKind::Config);
            assert_eq!(e.giong_code(), Code::PostgresConfig);
            let text = e.to_string();
            assert!(text.contains("`tls` feature"), "{text}");
            text
        };
        for mode in ["require", "verify-ca", "verify-full"] {
            let url = format!("postgres://u@db.internal/db?sslmode={mode}");
            let text = needs(Config::from_url(&url).unwrap_err());
            assert!(text.contains(&format!("sslmode={mode}")), "{text}");
        }
        needs(Config::from_url("postgres://u@db.internal/db?sslrootcert=/ca.pem").unwrap_err());
        // Refused for the same reason as with the feature.
        let prefer = Config::from_url("postgres://u@db.internal/db?sslmode=prefer").unwrap_err();
        assert!(prefer.to_string().contains("silently"));

        // A remote host uses TLS unless told not to: refused when connecting.
        let remote = Config::from_url("postgres://u@db.internal/db").unwrap();
        let text = needs(remote.check_plain().unwrap_err());
        assert!(text.contains("db.internal"), "{text}");
        assert!(plain(&Config::new().host("10.1.2.3").tls(Tls::Disable)));
        assert!(plain(
            &Config::from_url("postgres://u@db.internal/db?sslmode=disable").unwrap()
        ));
        assert!(plain(&Config::new().host("127.0.0.1")));
        assert!(plain(&Config::new().host("localhost")));
        assert!(plain(&Config::new().host("/tmp")));
    }

    #[test]
    fn statement_timeout_can_be_left_to_the_server() {
        let c = Config::new();
        assert_eq!(c.statement_timeout, Some(Duration::from_secs(30)));
        let c = c.statement_timeout(Duration::from_secs(5));
        assert_eq!(c.statement_timeout, Some(Duration::from_secs(5)));
        assert_eq!(c.statement_timeout(None).statement_timeout, None);
    }

    #[test]
    fn require_auth_reads_libpq_names() {
        let c = Config::from_url("postgres://u@h/db?require_auth=scram-sha-256,md5").unwrap();
        assert_eq!(
            c.require_auth,
            Some(vec![AuthMethod::ScramSha256, AuthMethod::Md5])
        );
        let err = |url: &str| Config::from_url(url).unwrap_err().to_string();
        assert!(err("postgres://u@h/db?require_auth=!md5").contains("not the ones"));
        assert!(err("postgres://u@h/db?require_auth=gss").contains("not a method"));
    }
    #[test]
    fn a_password_cut_by_an_unescaped_slash_or_question_mark_is_never_quoted() {
        for url in [
            "postgres://app:s3cr/et@db/x",
            "postgres://app:pa?ss@db/x",
            "postgres://app:se:cr/et@db/x",
            "postgres://app:pa?ss=1@db",
            "postgres://app:pa%zz/ss@db",
            // Read without an error, these would connect to the host "app"
            // with a piece of the password as the port and the rest, with
            // the real host, as the database name.
            "postgres://app:12/34@db/x",
            "postgres://app:p@ss/word@db/x",
        ] {
            let e = Config::from_url(url).unwrap_err().to_string();
            assert!(e.contains("percent-encode"), "{url}: {e}");
            for piece in ["s3cr", "et", "pa", "ss", "cr", "zz", "12", "34", "word"] {
                assert!(!e.contains(&format!("\"{piece}")), "{url}: {e}");
                assert!(!e.contains(&format!("{piece}\"")), "{url}: {e}");
            }
        }
        // An @ in a parameter is fine when the URL reads.
        let c = Config::from_url("postgres://db/x?application_name=me@here").unwrap();
        assert_eq!(c.application_name.as_deref(), Some("me@here"));
        // Encoded, the same passwords work, and so does an @ in the
        // database name.
        let c = Config::from_url("postgres://app:s3cr%2Fet@db/x%40y").unwrap();
        assert_eq!(c.password.as_deref(), Some("s3cr/et"));
        assert_eq!(c.target(), "db:5432");
        assert_eq!(c.dbname.as_deref(), Some("x@y"));
    }

    /// A file a URL names is read under the grant of the code that parses
    /// it: also when the name is a link out of a granted directory.
    #[cfg(all(feature = "unstable-grants", feature = "tls", unix))]
    #[test]
    fn a_file_in_a_url_needs_a_grant() {
        use giong::error::Code;
        use giong::grant::{Access, Grant};
        let base = std::env::temp_dir().join(format!("giong-postgres-url-{}", std::process::id()));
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
            let url = |file: &std::path::Path| {
                format!("postgres://u@h/db?sslrootcert={}", file.display())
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
