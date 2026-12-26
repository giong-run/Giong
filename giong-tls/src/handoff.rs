//! A TLS 1.3 connection's record state, written out so that another process
//! (a new build of the service, on deploy) can go on with the connection
//! where this one stopped: no new handshake for the client.
//!
//! Only a connection [`Records`](crate::records::Records) holds can move:
//! TLS 1.3 after its handshake, keys in the process (not kTLS), nothing
//! waiting to be sent, no decrypted data waiting to be read, no
//! post-handshake message half received. What moves is what the records
//! need: the two directions' AEAD keys, IVs and sequence numbers, the
//! suite's record limit, ALPN, the peer's certificates, whether the session
//! was resumed, the ciphertext received but not yet opened, and a server's
//! own key schedule: its two application traffic secrets, from which a
//! `KeyUpdate` derives the next keys.
//!
//! A server keeps its own key schedule when giong-tls caught its traffic
//! secrets during the handshake (configurations giong-tls makes). One whose
//! schedule rustls kept (its `KernelConnection`, which gives the secrets
//! out only as keys and IVs), and a client, move without one and cannot
//! change their keys: a `KeyUpdate` from the peer, or this side reaching
//! the suite's record limit (2^24.5 records for AES-GCM), ends the
//! connection with an alert, and the client connects again.
//!
//! The state holds secrets. [`HandoffState`] zeroes its bytes when dropped;
//! the caller sends it only to a process it has checked (giong-http checks
//! the peer's user and executable), and the receiver drops it as soon as
//! the stream is rebuilt.
//!
//! The format starts with a magic and a version: a build that reads another
//! version refuses the state with `GIONG-E0058` (`Code::HandoffState`), as
//! it refuses one cut short or naming what it lacks.

use std::io;

/// `G` `T` `H` and the format's version.
const MAGIC: [u8; 3] = *b"GTH";
pub(crate) const VERSION: u8 = 1;

/// Bytes that describe a TLS connection's record state, zeroed when
/// dropped. Hidden from the documentation and outside the semver promise
/// (`unstable-handoff`).
#[doc(hidden)]
pub struct HandoffState(Vec<u8>);

impl HandoffState {
    /// State received from another process.
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for HandoffState {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

impl std::fmt::Debug for HandoffState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HandoffState({} bytes)", self.0.len())
    }
}

/// Zeroes `bytes` (all of its capacity) in a way the compiler keeps.
pub(crate) fn wipe(bytes: &mut Vec<u8>) {
    let cap = bytes.capacity();
    let ptr = bytes.as_mut_ptr();
    for i in 0..cap {
        // SAFETY: within the vector's allocation; volatile, so that the
        // writes are not removed as dead stores.
        unsafe { std::ptr::write_volatile(ptr.add(i), 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    bytes.clear();
}

/// What [`header`] writes.
pub(crate) const HEADER_LEN: usize = MAGIC.len() + 1;

pub(crate) fn header(out: &mut Vec<u8>) {
    out.extend_from_slice(&MAGIC);
    out.push(VERSION);
}

pub(crate) fn invalid(what: &str) -> io::Error {
    giong::error::Error::new(
        giong::error::Code::HandoffState,
        format!("the TLS state handed over is not usable: {what}"),
        "hand connections over between builds of giong-tls that write the same state format, \
         with the same TLS features; this connection closes and its client connects again.",
    )
    .into()
}

/// Reads the fields of a state in order.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> io::Result<Self> {
        let mut r = Self { bytes };
        if r.take(3)? != MAGIC {
            return Err(invalid("it does not start as a giong-tls state"));
        }
        let version = r.u8()?;
        if version != VERSION {
            return Err(invalid(&format!(
                "format version {version}, this build reads {VERSION}"
            )));
        }
        Ok(r)
    }

    pub(crate) fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.bytes.len() < n {
            return Err(invalid("it is cut short"));
        }
        let (head, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Ok(head)
    }

    pub(crate) fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().expect("2")))
    }

    pub(crate) fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().expect("4")))
    }

    pub(crate) fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().expect("8")))
    }

    /// The rest, after the last field.
    pub(crate) fn rest(self) -> &'a [u8] {
        self.bytes
    }
}
