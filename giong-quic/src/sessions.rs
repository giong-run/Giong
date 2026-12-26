//! TLS sessions that remember the limits they were given under.
//!
//! A client that comes back with early data keeps within the transport
//! parameters its ticket came with, so a server that has lowered one since
//! must not take early data (RFC 9000, 7.4.1): the client would find the
//! lower one in the answer and end the connection. rustls decides on early
//! data as it reads the ClientHello, by the session it finds in the store,
//! and a store outlives the endpoint that filled it.

use std::sync::Arc;

use rustls::server::StoresServerSessions;

use crate::config::TransportConfig;

/// What every session kept here starts with. It stands for the limits that
/// are the same for every server too (`active_connection_id_limit` is 5, no
/// DATAGRAM frames, on both engines): lower one, and change this.
const MARK: &[u8; 16] = b"giong-quic 0rtt1";

/// Of the parameters in RFC 9000 (7.4.1) those a server can be configured
/// with.
type Limits = [u32; 4];

/// A session store for a server that takes early data: a session kept under
/// a limit higher than today's, or by who does not say, is not found. The
/// client then goes through a full handshake once, and gets a new ticket.
#[derive(Debug)]
pub(crate) struct Sessions {
    store: Arc<dyn StoresServerSessions>,
    limits: Limits,
}

impl Sessions {
    pub(crate) fn new(store: Arc<dyn StoresServerSessions>, t: &TransportConfig) -> Sessions {
        Sessions {
            store,
            limits: [
                t.connection_window,
                t.stream_window,
                t.max_bidi_streams,
                t.max_uni_streams,
            ],
        }
    }

    /// The session in `kept`, if this server allows all that the one before
    /// it did.
    fn open(&self, mut kept: Vec<u8>) -> Option<Vec<u8>> {
        let mut rest = kept.strip_prefix(MARK)?;
        for now in self.limits {
            let (then, more) = rest.split_first_chunk()?;
            if u32::from_be_bytes(*then) > now {
                return None;
            }
            rest = more;
        }
        let at = kept.len() - rest.len();
        Some(kept.split_off(at))
    }
}

impl StoresServerSessions for Sessions {
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> bool {
        let mut kept = MARK.to_vec();
        for limit in self.limits {
            kept.extend_from_slice(&limit.to_be_bytes());
        }
        kept.extend_from_slice(&value);
        self.store.put(key, kept)
    }

    fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.open(self.store.get(key)?)
    }

    fn take(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.open(self.store.take(key)?)
    }

    fn can_cache(&self) -> bool {
        self.store.can_cache()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::server::ServerSessionMemoryCache;

    #[test]
    fn a_session_is_found_under_the_same_limits_or_higher_ones() {
        let store = ServerSessionMemoryCache::new(16);
        let with = |connection, stream, bidi, uni| {
            let t = TransportConfig::default()
                .windows(stream, connection)
                .max_streams(bidi, uni);
            Sessions::new(store.clone(), &t)
        };
        let found = |by: Sessions| {
            assert!(with(1000, 100, 10, 20).put(b"key".to_vec(), b"session".to_vec()));
            assert_eq!(by.get(b"key"), by.take(b"key"));
            assert_eq!(by.take(b"key"), None, "taken once, found or not");
            assert!(with(1000, 100, 10, 20).put(b"key".to_vec(), b"session".to_vec()));
            by.take(b"key")
        };
        for by in [with(1000, 100, 10, 20), with(1001, 101, 11, 21)] {
            assert_eq!(found(by).as_deref(), Some(&b"session"[..]));
        }
        for by in [
            with(999, 100, 10, 20),
            with(1000, 99, 10, 20),
            with(1000, 100, 9, 20),
            with(1000, 100, 10, 19),
        ] {
            assert_eq!(found(by), None);
        }
        // One of a server that keeps no limits, whatever is in it.
        for other in [&b""[..], &MARK[..], b"giong-quic 0rtt1 and more", &[4; 200]] {
            store.put(b"key".to_vec(), other.to_vec());
            assert_eq!(with(1000, 100, 10, 20).take(b"key"), None);
        }
    }
}
