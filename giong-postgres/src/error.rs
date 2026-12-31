//! Errors: what went wrong, and what to do about it.

use std::fmt;
use std::io;
use std::sync::Arc;

use giong::error::Code;

/// An error from giong-postgres.
///
/// Every error says what happened and, where there is one, what to do about
/// it. It is shown with the giong error code of its kind in front, and the
/// link to that code's page at the end: `GIONG-E3003: password
/// authentication failed for user "app". See https://…/E3003.md`.
/// [`kind`](Self::kind) tells errors apart in code; errors the server
/// reported carry its fields in [`db`](Self::db), with the SQLSTATE code in
/// [`server_code`](Self::server_code).
///
/// Errors are cheap to clone, and convert into [`std::io::Error`], so `?`
/// works in functions that return `io::Result`; there,
/// [`giong::error::code`] finds the code, and
/// [`giong::error::Error::get_ref`] gives this error back.
#[derive(Clone)]
pub struct Error(Arc<Inner>);

struct Inner {
    kind: ErrorKind,
    message: String,
    db: Option<DbError>,
    /// A SQLSTATE for an error the server did not send as such (a `COMMIT`
    /// it turned into a rollback).
    sqlstate: Option<&'static str>,
    source: Option<Arc<io::Error>>,
}

/// What kind of error it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The configuration or the connection URL is not valid.
    Config,
    /// Opening the connection failed: name resolution, TCP, TLS, or the
    /// connect timeout.
    Connect,
    /// The server refused the credentials, or asked for an authentication
    /// method this crate does not support.
    Auth,
    /// The server reported an error for the statement ([`Error::db`] has
    /// the details), or turned a `COMMIT` into a rollback because a statement
    /// in the transaction failed earlier, or skipped a statement for that
    /// reason ([`Error::server_code`] is `25P02` and [`Error::db`] is
    /// `None`), or refused a statement or `COMMIT` in a
    /// [`Transaction`](crate::Transaction) in which a statement was given up
    /// before its answer came ([`Error::server_code`] and [`Error::db`] are
    /// `None`).
    Db,
    /// A value could not be converted between Rust and PostgreSQL: a
    /// parameter, or a column read with [`Row::get`](crate::Row::get).
    Type,
    /// [`query_one`](crate::Client::query_one) found no row or more than one.
    RowCount,
    /// The result was larger than
    /// [`Config::max_result_size`](crate::Config::max_result_size).
    TooLarge,
    /// The connection is closed: the server closed it, the network failed, or
    /// an earlier error broke it. Open a new one (a [`Pool`](crate::Pool) does
    /// this by itself).
    Closed,
    /// No pooled connection became free within
    /// [`Pool::wait_timeout`](crate::Pool::wait_timeout).
    PoolTimeout,
    /// The server sent something this crate cannot understand. The connection
    /// is closed.
    Protocol,
    /// The statement cannot be sent this way, and was not: a statement that
    /// controls a transaction or changes the session (`SET`, `LISTEN`,
    /// `COPY ... FROM STDIN` and the like) on the connections a
    /// [`Pool`](crate::Pool) shares between tasks; or SQL given to
    /// `copy_in` or `copy_out` (the `copy` feature) that is not one
    /// `COPY ... FROM STDIN` or `COPY ... TO STDOUT` statement. The message
    /// says what to use instead.
    Statement,
    /// A `Listener` may have missed notifications: its
    /// connection closed and a new one now listens, or more notifications
    /// waited than it keeps. Not a failure: read the state the notifications
    /// report on again, then call `recv` again. Only with the `listen`
    /// feature.
    NotificationsMissed,
}

impl ErrorKind {
    /// The giong error code for errors of this kind, `GIONG-E3001` to
    /// `GIONG-E3012`.
    pub fn giong_code(self) -> Code {
        match self {
            ErrorKind::Config => Code::PostgresConfig,
            ErrorKind::Connect => Code::PostgresConnect,
            ErrorKind::Auth => Code::PostgresAuth,
            ErrorKind::Db => Code::PostgresServer,
            ErrorKind::Type => Code::PostgresType,
            ErrorKind::RowCount => Code::PostgresRowCount,
            ErrorKind::TooLarge => Code::PostgresTooLarge,
            ErrorKind::Closed => Code::PostgresClosed,
            ErrorKind::PoolTimeout => Code::PostgresPoolTimeout,
            ErrorKind::Protocol => Code::PostgresProtocol,
            ErrorKind::Statement => Code::PostgresStatement,
            ErrorKind::NotificationsMissed => Code::PostgresNotificationsMissed,
        }
    }
}

impl Error {
    pub(crate) fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self(Arc::new(Inner {
            kind,
            message: message.into(),
            db: None,
            sqlstate: None,
            source: None,
        }))
    }

    /// An error of kind [`ErrorKind::Db`] that the server did not report as
    /// an error, with the SQLSTATE that describes it.
    pub(crate) fn with_sqlstate(sqlstate: &'static str, message: impl Into<String>) -> Self {
        Self(Arc::new(Inner {
            kind: ErrorKind::Db,
            message: message.into(),
            db: None,
            sqlstate: Some(sqlstate),
            source: None,
        }))
    }

    pub(crate) fn io(kind: ErrorKind, message: impl Into<String>, source: io::Error) -> Self {
        Self(Arc::new(Inner {
            kind,
            message: message.into(),
            db: None,
            sqlstate: None,
            source: Some(Arc::new(source)),
        }))
    }

    pub(crate) fn from_db(db: DbError, note: Option<String>) -> Self {
        Self(Arc::new(Inner {
            kind: ErrorKind::Db,
            message: note.unwrap_or_default(),
            db: Some(db),
            sqlstate: None,
            source: None,
        }))
    }

    pub(crate) fn with_db(kind: ErrorKind, message: impl Into<String>, db: DbError) -> Self {
        Self(Arc::new(Inner {
            kind,
            message: message.into(),
            db: Some(db),
            sqlstate: None,
            source: None,
        }))
    }

    /// An error for a value that cannot be converted, for implementations of
    /// [`ToSql`](crate::ToSql) and [`FromSql`](crate::FromSql). Say what the
    /// value was and what would work instead.
    pub fn conversion(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Type, message)
    }

    pub(crate) fn config(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Config, message)
    }

    pub(crate) fn protocol(message: impl Into<String>) -> Self {
        Self::new(
            ErrorKind::Protocol,
            format!(
                "{}; the connection was closed (is this really a PostgreSQL server?)",
                message.into()
            ),
        )
    }

    pub(crate) fn closed(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Closed, message)
    }

    /// The same error with `context` in front of its message.
    pub(crate) fn context(&self, context: &str) -> Self {
        Self(Arc::new(Inner {
            kind: self.0.kind,
            message: if self.0.message.is_empty() {
                context.to_owned()
            } else {
                format!("{context}: {}", self.0.message)
            },
            db: self.0.db.clone(),
            sqlstate: self.0.sqlstate,
            source: self.0.source.clone(),
        }))
    }

    /// What kind of error this is.
    pub fn kind(&self) -> ErrorKind {
        self.0.kind
    }

    /// The giong error code, the one shown in front of the message: one
    /// for each [`ErrorKind`], and [`Code::GrantDenied`] for a connection
    /// that a capability grant refused. For the server's own code, see
    /// [`server_code`](Self::server_code).
    pub fn giong_code(&self) -> Code {
        giong::companion::refusal_code(self).unwrap_or_else(|| self.0.kind.giong_code())
    }

    /// The error the server reported, for [`ErrorKind::Db`] (and for
    /// [`ErrorKind::Auth`] when the server refused the credentials, and for
    /// [`ErrorKind::Closed`] when it said why it closed the connection).
    pub fn db(&self) -> Option<&DbError> {
        self.0.db.as_ref()
    }

    /// The SQLSTATE code of the server's error, such as `"23505"` for a
    /// unique violation. The codes are listed in the PostgreSQL manual,
    /// appendix A. A `COMMIT` that the server turned into a rollback has
    /// `"25P02"` (in failed SQL transaction), with no [`db`](Self::db), and so
    /// does a statement that the server skipped because one sent with it in
    /// its [`Transaction`](crate::Transaction) failed. For giong's own code,
    /// see [`giong_code`](Self::giong_code).
    pub fn server_code(&self) -> Option<&str> {
        match &self.0.db {
            Some(db) => Some(db.code()),
            None => self.0.sqlstate,
        }
    }

    /// Whether trying again may succeed: the connection could not be
    /// opened or broke, no pooled connection became free in time, or the
    /// server reported a serialization failure (`40001`), a deadlock
    /// (`40P01`), a lock it could not take (`55P03`), too many connections
    /// (`53300`), a connection error (class `08`), that it is shutting down
    /// or starting (`57P01`, `57P02`, `57P03`), or that it is a standby
    /// (`25006`, after a failover: a [`Pool`](crate::Pool) opens a new
    /// connection for the next try).
    ///
    /// A statement that changes data may have run before a
    /// [`Closed`](ErrorKind::Closed) error: retrying it may run it twice. A
    /// transaction that failed with `40001` or `40P01` is retried from its
    /// start, not from the failed statement. A statement stopped by the
    /// statement timeout (`57014`) is not counted: it would most likely run
    /// as long again. Nor is [`NotificationsMissed`](ErrorKind::NotificationsMissed):
    /// it asks for the state to be read again, which a retry loop would skip.
    pub fn is_transient(&self) -> bool {
        if giong::grant::is_refusal(self) {
            return false;
        }
        match self.0.kind {
            ErrorKind::Connect | ErrorKind::Closed | ErrorKind::PoolTimeout => true,
            ErrorKind::Db => match self.server_code() {
                Some(code) => {
                    code.starts_with("08")
                        || matches!(
                            code,
                            "40001"
                                | "40P01"
                                | "55P03"
                                | "53300"
                                | "57P01"
                                | "57P02"
                                | "57P03"
                                | "25006"
                        )
                }
                None => false,
            },
            _ => false,
        }
    }
}

impl Error {
    /// What happened: the message, the server's error and the cause, without
    /// the code and the link.
    pub(crate) fn what(&self) -> String {
        let inner = &self.0;
        let mut parts = Vec::with_capacity(3);
        if !inner.message.is_empty() {
            parts.push(inner.message.clone());
        }
        if let Some(db) = &inner.db {
            parts.push(db.to_string());
        }
        if let Some(source) = &inner.source {
            parts.push(giong::companion::cause(self.giong_code(), source));
        }
        parts.join(": ")
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = self.giong_code();
        let what = self.what();
        let stop = if what.ends_with('.') { "" } else { "." };
        write!(f, "{code}: {what}{stop} See {}", code.url())
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Error")
            .field("kind", &self.0.kind)
            .field("message", &self.to_string())
            .finish()
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.0.source {
            Some(e) => Some(&**e),
            None => self.0.db.as_ref().map(|db| db as _),
        }
    }
}

impl From<Error> for io::Error {
    fn from(e: Error) -> Self {
        let kind = match (&e.0.source, e.kind()) {
            (Some(source), _) => source.kind(),
            (None, ErrorKind::Config | ErrorKind::Statement) => io::ErrorKind::InvalidInput,
            (None, ErrorKind::Auth) => io::ErrorKind::PermissionDenied,
            (None, ErrorKind::Type | ErrorKind::Protocol) => io::ErrorKind::InvalidData,
            (None, ErrorKind::PoolTimeout) => io::ErrorKind::TimedOut,
            (None, ErrorKind::Closed) => io::ErrorKind::ConnectionAborted,
            (None, _) => io::ErrorKind::Other,
        };
        io::Error::new(kind, giong::error::Error::wrap(e.giong_code(), e))
    }
}

/// An error reported by the server, with the fields of its `ErrorResponse`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DbError {
    severity: String,
    code: String,
    message: String,
    detail: Option<String>,
    hint: Option<String>,
    position: Option<u32>,
    where_: Option<String>,
    schema: Option<String>,
    table: Option<String>,
    column: Option<String>,
    constraint: Option<String>,
    routine: Option<String>,
}

impl DbError {
    /// Reads the fields of an `ErrorResponse` or `NoticeResponse` body.
    pub(crate) fn parse(body: &[u8]) -> Result<Self, Error> {
        let mut e = DbError {
            severity: String::new(),
            code: String::new(),
            message: String::new(),
            detail: None,
            hint: None,
            position: None,
            where_: None,
            schema: None,
            table: None,
            column: None,
            constraint: None,
            routine: None,
        };
        let mut rest = body;
        loop {
            let (&field, tail) = rest
                .split_first()
                .ok_or_else(|| Error::protocol("an error message from the server is truncated"))?;
            if field == 0 {
                break;
            }
            let end = tail
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| Error::protocol("an error message from the server is truncated"))?;
            let value = String::from_utf8_lossy(&tail[..end]).into_owned();
            rest = &tail[end + 1..];
            match field {
                b'V' => e.severity = value,
                b'S' if e.severity.is_empty() => e.severity = value,
                b'C' => e.code = value,
                b'M' => e.message = value,
                b'D' => e.detail = Some(value),
                b'H' => e.hint = Some(value),
                b'P' => e.position = value.parse().ok(),
                b'W' => e.where_ = Some(value),
                b's' => e.schema = Some(value),
                b't' => e.table = Some(value),
                b'c' => e.column = Some(value),
                b'n' => e.constraint = Some(value),
                b'R' => e.routine = Some(value),
                _ => {}
            }
        }
        Ok(e)
    }

    /// `ERROR`, `FATAL` or `PANIC` (not localized).
    pub fn severity(&self) -> &str {
        &self.severity
    }

    /// The SQLSTATE code, such as `"23505"` (unique violation) or `"40001"`
    /// (serialization failure).
    pub fn code(&self) -> &str {
        &self.code
    }

    /// The primary message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// More detail, when the server gave it.
    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    /// A suggestion from the server about what to do.
    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }

    /// Where in the SQL text the error is, as a 1-based character position.
    pub fn position(&self) -> Option<u32> {
        self.position
    }

    /// The call stack, for errors inside functions.
    pub fn where_(&self) -> Option<&str> {
        self.where_.as_deref()
    }

    /// The schema of the object the error is about.
    pub fn schema(&self) -> Option<&str> {
        self.schema.as_deref()
    }

    /// The table the error is about.
    pub fn table(&self) -> Option<&str> {
        self.table.as_deref()
    }

    /// The column the error is about.
    pub fn column(&self) -> Option<&str> {
        self.column.as_deref()
    }

    /// The constraint that was violated.
    pub fn constraint(&self) -> Option<&str> {
        self.constraint.as_deref()
    }

    /// The name of the server's source-code routine that reported the error,
    /// such as `RevalidateCachedQuery`. Unlike the message, it is never
    /// translated, so it tells errors with the same SQLSTATE apart whatever
    /// the server's `lc_messages`.
    pub fn routine(&self) -> Option<&str> {
        self.routine.as_deref()
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}: {}", self.severity, self.code, self.message)?;
        if let Some(detail) = &self.detail {
            write!(f, " (detail: {detail})")?;
        }
        if let Some(hint) = &self.hint {
            write!(f, " (hint: {hint})")?;
        }
        if let Some(position) = self.position {
            write!(f, " (at character {position})")?;
        }
        Ok(())
    }
}

impl std::error::Error for DbError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_with_its_giong_code_and_link() {
        let e = Error::new(
            ErrorKind::Auth,
            "password authentication failed for user \"app\"",
        );
        assert_eq!(
            e.to_string(),
            "GIONG-E3003: password authentication failed for user \"app\". See \
             https://github.com/giong-run/Giong/blob/main/docs/errors/E3003.md"
                .replace("blob/main", concat!("blob/v", env!("CARGO_PKG_VERSION")))
        );
        assert_eq!(e.giong_code(), Code::PostgresAuth);
    }

    /// `giong::grant::is_refusal` looks there, and so do `is_transient` and
    /// whoever wants the system's own number.
    #[test]
    fn a_context_keeps_the_source_itself() {
        let source = io::Error::from_raw_os_error(5);
        let e = Error::io(ErrorKind::Connect, "cannot connect", source).context("the listener");
        assert!(e.to_string().contains("the listener: cannot connect: "));
        let source = std::error::Error::source(&e).unwrap();
        let source = source.downcast_ref::<io::Error>().unwrap();
        assert_eq!(source.raw_os_error(), Some(5));
    }

    #[test]
    fn the_code_and_the_error_survive_the_conversion_to_io() {
        let e = Error::new(ErrorKind::PoolTimeout, "no connection became free");
        let shown = e.to_string();
        let io: io::Error = e.into();
        assert_eq!(io.kind(), io::ErrorKind::TimedOut);
        assert_eq!(io.to_string(), shown);
        assert_eq!(giong::error::code(&io), Some(Code::PostgresPoolTimeout));
        let wrapped = io.get_ref().unwrap();
        let wrapped = wrapped.downcast_ref::<giong::error::Error>().unwrap();
        let back = wrapped.get_ref().unwrap().downcast_ref::<Error>().unwrap();
        assert_eq!(back.kind(), ErrorKind::PoolTimeout);
    }

    #[test]
    fn transient_errors_are_the_ones_worth_retrying() {
        let db = |code: &str| {
            // An ErrorResponse body: severity, SQLSTATE, message.
            let mut body = Vec::new();
            for (tag, value) in [(b'S', "ERROR"), (b'C', code), (b'M', "it failed")] {
                body.push(tag);
                body.extend_from_slice(value.as_bytes());
                body.push(0);
            }
            body.push(0);
            Error::from_db(DbError::parse(&body).unwrap(), None)
        };
        for code in [
            "40001", "40P01", "55P03", "53300", "57P01", "57P02", "57P03", "25006", "08006",
        ] {
            assert!(db(code).is_transient(), "{code}");
            assert_eq!(db(code).server_code(), Some(code));
        }
        for code in ["23505", "22012", "42601", "57014", "25P02", "28P01"] {
            assert!(!db(code).is_transient(), "{code}");
        }
        for kind in [
            ErrorKind::Connect,
            ErrorKind::Closed,
            ErrorKind::PoolTimeout,
        ] {
            assert!(Error::new(kind, "x").is_transient(), "{kind:?}");
        }
        for kind in [
            ErrorKind::Config,
            ErrorKind::Auth,
            ErrorKind::Type,
            ErrorKind::Statement,
            ErrorKind::NotificationsMissed,
        ] {
            assert!(!Error::new(kind, "x").is_transient(), "{kind:?}");
        }
        assert!(!Error::with_sqlstate("25P02", "rolled back").is_transient());
    }

    #[test]
    fn every_kind_has_its_own_code() {
        let kinds = [
            ErrorKind::Config,
            ErrorKind::Connect,
            ErrorKind::Auth,
            ErrorKind::Db,
            ErrorKind::Type,
            ErrorKind::RowCount,
            ErrorKind::TooLarge,
            ErrorKind::Closed,
            ErrorKind::PoolTimeout,
            ErrorKind::Protocol,
            ErrorKind::Statement,
            ErrorKind::NotificationsMissed,
        ];
        let codes: std::collections::HashSet<_> = kinds.iter().map(|k| k.giong_code()).collect();
        assert_eq!(codes.len(), kinds.len());
        assert!(codes.iter().all(|c| (3001..3100).contains(&c.number())));
    }
}
