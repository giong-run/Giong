//! The client's errors: what went wrong, and what to do about it.

use std::fmt;
use std::io;
use std::sync::Arc;

use giong::error::Code;

/// An error from the HTTP client.
///
/// [`kind`](Error::kind) says what went wrong; the message says where and how
/// to fix it, and starts with the error's giong code
/// (`GIONG-E1103: GET https://api.example.com/ did not finish within 30 s …`).
/// Cheap to clone. Converts into [`io::Error`], where
/// [`giong::error::code`] finds the code again.
#[derive(Clone)]
pub struct Error(Arc<Inner>);

struct Inner {
    kind: ErrorKind,
    message: String,
    status: Option<u16>,
    source: Option<Arc<io::Error>>,
    /// What to do about it, shown after the source.
    advice: Option<String>,
}

/// What kind of error an [`Error`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The URL, a header, the method or the client's settings are not valid.
    /// Nothing was sent.
    Request,
    /// Opening a connection failed: name resolution, TCP, TLS, or the
    /// connect timeout.
    Connect,
    /// The request did not finish within its timeout.
    Timeout,
    /// The response was larger than the client's limit.
    TooLarge,
    /// A redirect was not followed: too many of them, from HTTPS to HTTP,
    /// or a `Location` that is not a valid URL.
    Redirect,
    /// The connection closed before the whole response arrived, or the
    /// server reset the request's HTTP/2 stream.
    Closed,
    /// The server sent something that is not a valid HTTP/1.1 response, or
    /// broke a rule of HTTP/2.
    Protocol,
    /// [`Response::error_for_status`](super::Response::error_for_status)
    /// found a 4xx or 5xx status.
    Status,
    /// The body could not be read as asked: text that is not UTF-8, or a
    /// compressed body that is damaged or cut short.
    Decode,
    /// The proxy refused the tunnel to an `https` server or a WebSocket's
    /// (`407 Proxy Authentication Required`, `403`...) or did not answer as
    /// a proxy does. [`Error::status`] has its status, if it sent one.
    Proxy,
    /// A WebSocket upgrade (`Client::websocket`) was refused: the server
    /// answered with another status than `101` ([`Error::status`] has it)
    /// or a `101` that does not complete the handshake.
    #[cfg(feature = "websocket")]
    WebSocket,
}

impl ErrorKind {
    /// The giong error code for this kind.
    pub fn giong_code(self) -> Code {
        match self {
            ErrorKind::Request => Code::HttpClientRequest,
            ErrorKind::Connect => Code::HttpClientConnect,
            ErrorKind::Timeout => Code::HttpClientTimeout,
            ErrorKind::TooLarge => Code::HttpClientTooLarge,
            ErrorKind::Redirect => Code::HttpClientRedirect,
            ErrorKind::Closed => Code::HttpClientClosed,
            ErrorKind::Protocol => Code::HttpClientProtocol,
            ErrorKind::Status => Code::HttpClientStatus,
            ErrorKind::Decode => Code::HttpClientDecode,
            ErrorKind::Proxy => Code::HttpClientProxy,
            #[cfg(feature = "websocket")]
            ErrorKind::WebSocket => Code::WebSocketConnect,
        }
    }
}

impl Error {
    pub(crate) fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self(Arc::new(Inner {
            kind,
            message: message.into(),
            status: None,
            source: None,
            advice: None,
        }))
    }

    pub(crate) fn io(kind: ErrorKind, message: impl Into<String>, source: io::Error) -> Self {
        Self(Arc::new(Inner {
            kind,
            message: message.into(),
            status: None,
            source: Some(Arc::new(source)),
            advice: None,
        }))
    }

    pub(crate) fn from_status(status: u16, message: impl Into<String>) -> Self {
        Self(Arc::new(Inner {
            kind: ErrorKind::Status,
            message: message.into(),
            status: Some(status),
            source: None,
            advice: None,
        }))
    }

    pub(crate) fn proxy(status: Option<u16>, message: impl Into<String>) -> Self {
        Self(Arc::new(Inner {
            kind: ErrorKind::Proxy,
            message: message.into(),
            status,
            source: None,
            advice: None,
        }))
    }

    /// The same error with the HTTP status that caused it.
    #[cfg(feature = "websocket")]
    pub(crate) fn with_status(self, status: u16) -> Self {
        match Arc::try_unwrap(self.0) {
            Ok(mut inner) => {
                inner.status = Some(status);
                Self(Arc::new(inner))
            }
            Err(shared) => Self(shared),
        }
    }

    pub(crate) fn request(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Request, message)
    }

    /// The same error with `advice` after its message and source.
    pub(crate) fn advise(self, advice: impl Into<String>) -> Self {
        self.change(|e| e.advice = Some(advice.into()))
    }

    /// The same error, of a request that the answer of `by`, a URL, sent there.
    pub(crate) fn redirected(self, by: &str) -> Self {
        self.change(|e| e.message.push_str(&format!(" (redirected there by {by})")))
    }

    /// The same error but for `change`, which others that hold it do not see.
    fn change(self, change: impl FnOnce(&mut Inner)) -> Self {
        let mut inner = Arc::try_unwrap(self.0).unwrap_or_else(|shared| Inner {
            kind: shared.kind,
            message: shared.message.clone(),
            status: shared.status,
            source: shared.source.clone(),
            advice: shared.advice.clone(),
        });
        change(&mut inner);
        Self(Arc::new(inner))
    }

    /// What kind of error this is.
    pub fn kind(&self) -> ErrorKind {
        self.0.kind
    }

    /// The giong error code, shown at the start of the message: the one of
    /// its [`kind`](Self::kind), or [`Code::GrantDenied`] or
    /// [`Code::SecretDenied`] where a capability grant refused.
    pub fn giong_code(&self) -> Code {
        giong::companion::refusal_code(self).unwrap_or_else(|| self.0.kind.giong_code())
    }

    /// The response's status, for [`ErrorKind::Status`]; the proxy's, for
    /// [`ErrorKind::Proxy`].
    pub fn status(&self) -> Option<u16> {
        self.0.status
    }

    /// Whether sending the same request again may succeed: timeouts, failed
    /// connections and connections closed early. Whether it is safe to
    /// repeat (a `POST` may have been processed) is for the caller to say.
    pub fn is_transient(&self) -> bool {
        if giong::grant::is_refusal(self) {
            return false;
        }
        matches!(
            self.0.kind,
            ErrorKind::Connect | ErrorKind::Timeout | ErrorKind::Closed
        ) || self
            .0
            .status
            .is_some_and(|s| s == 429 || s == 502 || s == 503 || s == 504)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = self.giong_code();
        let mut what = self.0.message.clone();
        if let Some(source) = &self.0.source {
            what = format!("{what}: {}", giong::companion::cause(code, source));
        }
        if let Some(advice) = &self.0.advice {
            what = format!("{what}; {advice}");
        }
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
        self.0.source.as_deref().map(|e| e as _)
    }
}

impl From<Error> for io::Error {
    fn from(e: Error) -> Self {
        let kind = match (&e.0.source, e.kind()) {
            (Some(source), _) => source.kind(),
            (None, ErrorKind::Request) => io::ErrorKind::InvalidInput,
            (None, ErrorKind::Timeout) => io::ErrorKind::TimedOut,
            (None, ErrorKind::Protocol | ErrorKind::Decode) => io::ErrorKind::InvalidData,
            (None, ErrorKind::Closed) => io::ErrorKind::ConnectionAborted,
            (None, _) => io::ErrorKind::Other,
        };
        io::Error::new(kind, giong::error::Error::wrap(e.giong_code(), e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_with_its_code_and_link() {
        let e = Error::new(
            ErrorKind::Timeout,
            "GET http://x/ did not finish within 1 s",
        );
        assert_eq!(
            e.to_string(),
            "GIONG-E1103: GET http://x/ did not finish within 1 s. See \
             https://github.com/giong-run/Giong/blob/main/docs/errors/E1103.md"
                .replace("blob/main", concat!("blob/v", env!("CARGO_PKG_VERSION")))
        );
        let io: io::Error = e.into();
        assert_eq!(io.kind(), io::ErrorKind::TimedOut);
        assert_eq!(giong::error::code(&io), Some(Code::HttpClientTimeout));
    }

    #[test]
    fn advice_comes_after_the_source_and_keeps_it() {
        let reset = || io::Error::new(io::ErrorKind::ConnectionReset, "reset by peer");
        let e = Error::io(ErrorKind::Closed, "POST http://x/: reading failed", reset());
        let kept = e.clone();
        for e in [
            e.advise("retry if that is safe"),
            kept.advise("retry if that is safe"),
        ] {
            let text = e.to_string();
            assert!(
                text.starts_with(
                    "GIONG-E1106: POST http://x/: reading failed: reset by peer; retry if that \
                     is safe. See https://"
                ),
                "{text}"
            );
            assert_eq!(text.matches("GIONG-E1106").count(), 1, "{text}");
            assert_eq!(e.kind(), ErrorKind::Closed);
            assert_eq!(io::Error::from(e).kind(), io::ErrorKind::ConnectionReset);
        }
    }

    /// Also of an error that others hold too: `giong::grant::is_refusal` looks
    /// there, and whoever wants the system's own number.
    #[test]
    fn advice_keeps_the_source_itself() {
        let source = io::Error::from_raw_os_error(5);
        let e = Error::io(ErrorKind::Closed, "POST http://x/: reading failed", source);
        let _held = e.clone();
        let e = e.advise("retry if that is safe");
        let source = std::error::Error::source(&e).unwrap();
        let source = source.downcast_ref::<io::Error>().unwrap();
        assert_eq!(source.raw_os_error(), Some(5));
    }

    #[test]
    fn every_kind_has_its_own_code() {
        let kinds = [
            ErrorKind::Request,
            ErrorKind::Connect,
            ErrorKind::Timeout,
            ErrorKind::TooLarge,
            ErrorKind::Redirect,
            ErrorKind::Closed,
            ErrorKind::Protocol,
            ErrorKind::Status,
            ErrorKind::Decode,
            ErrorKind::Proxy,
        ];
        let mut codes: Vec<u16> = kinds.iter().map(|k| k.giong_code().number()).collect();
        codes.dedup();
        assert_eq!(codes, (1101..=1110).collect::<Vec<_>>());
    }
}
