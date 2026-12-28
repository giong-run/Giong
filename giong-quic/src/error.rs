//! Errors. Every error giong-quic returns is an `io::Error` carrying a giong
//! error code (`GIONG-E36xx`) with what happened and how to fix it.

use std::io;
use std::net::SocketAddr;

use giong::error::{Code, Error};

use crate::crypto::PANICKED;

fn raise(code: Code, message: String, fix: String) -> io::Error {
    Error::new(code, message, fix).into()
}

pub(crate) fn config(what: impl std::fmt::Display, fix: impl std::fmt::Display) -> io::Error {
    raise(Code::QuicConfig, what.to_string(), fix.to_string())
}

pub(crate) fn connect(e: impl std::fmt::Display) -> io::Error {
    connect_failed(Why::Other, e)
}

/// The error of a client endpoint bound to `local`, whose socket cannot
/// send to `to`.
pub(crate) fn other_family(local: SocketAddr, to: SocketAddr) -> io::Error {
    raise(
        Code::QuicConnect,
        format!(
            "the QUIC connection could not be set up: the endpoint is bound to {local}, which \
             cannot reach {to}"
        ),
        "bind the client endpoint to an address of the server's family: 0.0.0.0:0 for an IPv4 \
         server, [::]:0 for an IPv6 one (which reaches IPv4 servers too, except on Windows)."
            .to_string(),
    )
}

/// Why a connection was lost, for the fix its error names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    TimedOut,
    LocallyClosed,
    /// The peer refused the handshake with `handshake_failure` while
    /// `GIONG_TLS_KX=post-quantum-only` offered only post-quantum hybrids.
    NotPostQuantum,
    /// The endpoint's driver ended with a panic ([`DRIVER_PANICKED`]).
    DriverPanicked,
    /// The application's part of the TLS configuration panicked
    /// ([`PANICKED`]), here or at the peer.
    TlsPanicked,
    PeerTlsPanicked,
    Other,
}

/// What is said of an endpoint whose driver ended with a panic, and of its
/// connections.
pub(crate) const DRIVER_PANICKED: &str = "the task that drives the endpoint panicked";

/// The transport error code of the TLS alert `handshake_failure` (40):
/// CRYPTO_ERROR plus the alert (RFC 9001, section 4.8).
pub(crate) const HANDSHAKE_FAILURE: u64 = 0x100 + 40;

/// Why the peer closed a connection with transport error `code` and `reason`:
/// [`Why::NotPostQuantum`] for a handshake it refused under
/// `GIONG_TLS_KX=post-quantum-only`.
pub(crate) fn refused_by_peer(code: u64, reason: &[u8]) -> Why {
    if code == HANDSHAKE_FAILURE && crate::pq::kx() == crate::pq::Kx::PostQuantumOnly {
        Why::NotPostQuantum
    } else if reason == PANICKED.as_bytes() {
        Why::PeerTlsPanicked
    } else {
        Why::Other
    }
}

fn why(e: &quinn_proto::ConnectionError) -> Why {
    match e {
        quinn_proto::ConnectionError::TimedOut => Why::TimedOut,
        quinn_proto::ConnectionError::LocallyClosed => Why::LocallyClosed,
        quinn_proto::ConnectionError::TransportError(e) if e.reason == DRIVER_PANICKED => {
            Why::DriverPanicked
        }
        quinn_proto::ConnectionError::TransportError(e) if e.reason == PANICKED => Why::TlsPanicked,
        quinn_proto::ConnectionError::ConnectionClosed(c) => {
            refused_by_peer(u64::from(c.error_code), &c.reason)
        }
        _ => Why::Other,
    }
}

pub(crate) fn lost(e: &quinn_proto::ConnectionError) -> io::Error {
    lost_because(why(e), e)
}

/// The error of a connection that `e` ended before its handshake did.
pub(crate) fn connect_lost(e: &quinn_proto::ConnectionError) -> io::Error {
    connect_failed(why(e), e)
}

/// The error of a connection that could not be set up because of `e`.
pub(crate) fn connect_failed(why: Why, e: impl std::fmt::Display) -> io::Error {
    let fix = match why {
        Why::NotPostQuantum => return not_post_quantum(e),
        Why::DriverPanicked => DRIVER_FIX,
        Why::TlsPanicked => TLS_FIX,
        Why::PeerTlsPanicked => PEER_TLS_FIX,
        _ => {
            "check that the server listens on that address over UDP, that its certificate is \
             valid for the server name, and that both sides offer a common ALPN protocol."
        }
    };
    raise(
        Code::QuicConnect,
        format!("the QUIC connection could not be set up: {e}"),
        fix.to_string(),
    )
}

const DRIVER_FIX: &str = "the endpoint goes on without the connections it had: connect again. The \
                          panic hook has printed the panic and where it was; that is the fault to \
                          fix.";

const TLS_FIX: &str = "this program's own code in the rustls configuration panicked (what chooses \
                       or checks a certificate, logs secrets or keeps sessions). The panic hook \
                       has printed the panic and where it was; that is the fault to fix.";

const PEER_TLS_FIX: &str = "the peer's own code in its rustls configuration panicked: its output \
                            says where. The fault is there.";

/// `GIONG-E2016`: the peer refused a ClientHello offering only
/// post-quantum hybrids with `handshake_failure`, `e`.
fn not_post_quantum(e: impl std::fmt::Display) -> io::Error {
    raise(
        Code::TlsNotPostQuantum,
        format!(
            "the peer refused the handshake ({e}) while {} offered only post-quantum hybrids \
             (X25519MLKEM768, SecP384r1MLKEM1024): most likely it has no post-quantum key \
             exchange",
            crate::pq::kx_setting()
        ),
        "upgrade the peer to a QUIC stack with X25519MLKEM768 (giong-quic, quinn with rustls' \
         default provider, or one built on OpenSSL 3.5 or BoringSSL), or reach it from a \
         process without GIONG_TLS_KX=post-quantum-only."
            .to_string(),
    )
}

pub(crate) fn lost_because(why: Why, e: impl std::fmt::Display) -> io::Error {
    let fix = match why {
        Why::NotPostQuantum => return not_post_quantum(e),
        Why::TimedOut => {
            "the peer stopped answering: check the network path, or raise the idle timeout with \
             TransportConfig::idle_timeout."
        }
        Why::LocallyClosed => "this side closed the connection; open a new one.",
        Why::DriverPanicked => DRIVER_FIX,
        Why::TlsPanicked => TLS_FIX,
        Why::PeerTlsPanicked => PEER_TLS_FIX,
        Why::Other => {
            "the connection is gone; open a new one, and see the peer's logs for its reason."
        }
    };
    raise(
        Code::QuicConnectionLost,
        format!("the QUIC connection was lost: {e}"),
        fix.to_string(),
    )
}

/// What is asked of a sending half that was finished or reset, or is gone.
/// Not that the connection was lost, which the code stands for otherwise.
pub(crate) fn stream_closed() -> io::Error {
    raise(
        Code::QuicConnectionLost,
        "the stream is closed: it was finished or reset".to_string(),
        "write before SendStream::finish or reset, and open another stream for more. The \
         connection and its other streams go on."
            .to_string(),
    )
}

pub(crate) fn reset(code: u64) -> io::Error {
    raise(
        Code::QuicStreamReset,
        format!("the peer reset or stopped the stream with application error code {code}"),
        "the peer gave up on this stream; its error code says why. Retry on a new stream if \
         the request is idempotent."
            .to_string(),
    )
}

pub(crate) fn early_rejected() -> io::Error {
    raise(
        Code::QuicEarlyDataRejected,
        "the server refused the 0-RTT data this stream was opened in; nothing of it was \
         processed"
            .to_string(),
        "send the request again on a new stream: the handshake has ended, so a stream opened \
         now is not early data. Connection::handshake tells when that is."
            .to_string(),
    )
}

/// The application error code of a stream the peer reset or stopped
/// (`GIONG-E3604`); `None` for any other error.
pub(crate) fn reset_code(error: &io::Error) -> Option<u64> {
    let ours = error.get_ref()?.downcast_ref::<Error>()?;
    if ours.code() != Code::QuicStreamReset {
        return None;
    }
    // The message `reset` wrote ends with the code.
    ours.message().rsplit(' ').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_of_a_reset_reads_back() {
        for code in [0, 0x10b, 0x10c, (1 << 62) - 1] {
            assert_eq!(reset_code(&reset(code)), Some(code));
        }
        assert_eq!(reset_code(&connect("refused")), None);
        assert_eq!(reset_code(&io::Error::other("code 7")), None);
    }
}
