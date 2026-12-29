//! Kernel TLS (kTLS): rustls does the handshake, then the kernel encrypts and
//! decrypts the records of the connection.
//!
//! The parts, in the order a connection goes through them:
//!
//! 1. [`support`] probes once per process what the kernel can do: whether a
//!    socket takes the `tls` upper-layer protocol, which cipher suites it
//!    encrypts and decrypts, and whether it accepts new TLS 1.3 keys on a live
//!    connection (Linux 6.14). [`Plan`] decides from that, once per acceptor or
//!    connector, whether its connections may use kTLS.
//! 2. [`handshake`] attaches the `tls` protocol to the socket, runs the
//!    handshake with rustls' unbuffered API (which leaves every byte it has not
//!    used in our buffer), reads exactly up to the end of the record the
//!    handshake ended in, then hands the keys to the kernel.
//! 3. [`Kernel`] is what the stream keeps afterwards. Application data goes
//!    through the ordinary socket calls; the kernel returns other records
//!    (alerts, `NewSessionTicket`, `KeyUpdate`) one at a time with their type,
//!    and rustls' `KernelConnection` derives new keys and stores tickets.
//!
//! Every unsafe block here is a system call on the stream's descriptor with
//! buffers that live on the stack or the heap for the duration of the call.

use std::cell::RefMut;
use std::fmt;
use std::future::Future;
use std::io;
use std::mem;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use giong::error::Code;
use giong::net::TcpStream;
use giong::time::timeout;
use rustls::client::{ClientConnectionData, UnbufferedClientConnection};
use rustls::crypto::CryptoProvider;
use rustls::kernel::KernelConnection;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::server::{ServerConnectionData, UnbufferedServerConnection};
use rustls::unbuffered::{
    ConnectionState, EncodeError, UnbufferedConnectionCommon, UnbufferedStatus,
};
use rustls::{
    CipherSuite, ClientConfig, ConnectionTrafficSecrets, ExtractedSecrets, HandshakeKind,
    ServerConfig, SupportedCipherSuite,
};

use crate::sys::{AsRawFd, RawFd};
use crate::{coded, tls_error, Engine, TlsStream};

/// The error the kernel's TLS returns while it waits for new keys after a
/// KeyUpdate. Kernel TLS is Linux's; elsewhere setting it up always fails
/// and the value is never seen, so it is one no system call returns.
#[cfg(target_os = "linux")]
const EKEYEXPIRED: i32 = libc::EKEYEXPIRED;
#[cfg(not(target_os = "linux"))]
const EKEYEXPIRED: i32 = -1;

/// Whether TLS connections hand their records to the kernel after the
/// handshake: see [`TlsAcceptor::ktls`](crate::TlsAcceptor::ktls).
///
/// With kernel TLS (kTLS), rustls still does the handshake and checks the
/// certificates; afterwards the kernel encrypts what the program sends and
/// decrypts what it receives, and the program uses plain socket calls. That
/// saves a copy of every byte and lets the kernel send straight from its own
/// buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Ktls {
    /// rustls encrypts and decrypts in the process. The default.
    #[default]
    Off,
    /// The kernel takes a connection when it can do everything rustls would
    /// have done for it; otherwise the connection stays in the process.
    /// Fails because of kTLS only if the kernel then refuses keys it said it
    /// would take (`GIONG-E2010`): by then rustls has handed the connection
    /// over, and it cannot go back to the process.
    ///
    /// "Everything" means: the kernel has the `tls` module, encrypts and
    /// decrypts every cipher suite the configuration allows, and, when TLS
    /// 1.3 is allowed, takes new keys on a live connection (Linux 6.14 or
    /// newer). Without that last part a TLS 1.3 connection could not follow
    /// a peer's `KeyUpdate`, so on older kernels connections stay in the
    /// process. A stream on which `TcpStream::recv` was already used (a
    /// database client's plaintext greeting) also stays in the process.
    ///
    /// The check covers every cipher suite of the configuration's crypto
    /// provider, for TLS 1.2 and 1.3 alike, even if the configuration
    /// allows only one of the versions (rustls does not say which it
    /// allows). For a TLS 1.2-only configuration on a kernel before 6.14,
    /// give it a provider with only the TLS 1.2 suites.
    Auto,
    /// The kernel takes every connection, or the handshake fails with
    /// `GIONG-E2009`. Also allows TLS 1.3 on kernels older than 6.14, where
    /// a peer's `KeyUpdate` ends the connection (`GIONG-E2011`).
    Required,
}

// ------------------------------------------------------------ kernel ABI

// From <linux/tcp.h> and <linux/tls.h>; stable kernel ABI.
#[cfg(unix)]
const TCP_ULP: libc::c_int = 31;
const SOL_TLS: libc::c_int = 282;
const TLS_TX: libc::c_int = 1;
const TLS_RX: libc::c_int = 2;
#[cfg(unix)]
const TLS_SET_RECORD_TYPE: libc::c_int = 1;
#[cfg(unix)]
const TLS_GET_RECORD_TYPE: libc::c_int = 2;
/// Linux 6.0+: the peer does not pad TLS 1.3 records, so the kernel may
/// decrypt straight into the receiver's buffer (`TLS_RX_EXPECT_NO_PAD`).
const TLS_RX_EXPECT_NO_PAD: libc::c_int = 4;

const TLS_1_2_VERSION: u16 = 0x0303;
const TLS_1_3_VERSION: u16 = 0x0304;
const TLS_CIPHER_AES_GCM_128: u16 = 51;
const TLS_CIPHER_AES_GCM_256: u16 = 52;
const TLS_CIPHER_CHACHA20_POLY1305: u16 = 54;

// TLS record content types (RFC 8446, section 5.1).
const CHANGE_CIPHER_SPEC: u8 = 20;
const ALERT: u8 = 21;
const HANDSHAKE: u8 = 22;
const APPLICATION_DATA: u8 = 23;

// Handshake message types used after the handshake.
const HELLO_REQUEST: u8 = 0;
const CLIENT_HELLO: u8 = 1;
const NEW_SESSION_TICKET: u8 = 4;
const KEY_UPDATE: u8 = 24;

// Alert descriptions giong-tls sends or recognises.
const ALERT_WARNING: u8 = 1;
const ALERT_FATAL: u8 = 2;
const CLOSE_NOTIFY: u8 = 0;
const UNEXPECTED_MESSAGE: u8 = 10;
const ILLEGAL_PARAMETER: u8 = 47;
const DECODE_ERROR: u8 = 50;
const USER_CANCELED: u8 = 90;
const NO_RENEGOTIATION: u8 = 100;

/// The largest plaintext a record carries (2^14 bytes).
const MAX_PLAINTEXT: usize = 1 << 14;
/// The largest record on the wire: header, TLS 1.2's allowance for
/// expansion (RFC 5246, section 6.2.3), plaintext.
const MAX_RECORD: usize = 5 + MAX_PLAINTEXT + 2048;
/// The most a handshake may leave in the incoming buffer: a whole handshake
/// message (at most 64 KiB in rustls) and the records around it.
const MAX_INCOMING: usize = (64 << 10) + 2 * MAX_RECORD;
/// The largest post-handshake handshake message accepted, as in rustls.
const MAX_HANDSHAKE_MESSAGE: usize = 0xffff;

/// The protocol version, as the kernel names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Version {
    Tls12,
    Tls13,
}

impl Version {
    fn wire(self) -> u16 {
        match self {
            Version::Tls12 => TLS_1_2_VERSION,
            Version::Tls13 => TLS_1_3_VERSION,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Version::Tls12 => "TLS 1.2",
            Version::Tls13 => "TLS 1.3",
        }
    }
}

/// The record ciphers the kernel and rustls' `ring` provider have in common.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cipher {
    Aes128Gcm,
    Aes256Gcm,
    Chacha20Poly1305,
}

const CIPHERS: [Cipher; 3] = [
    Cipher::Aes128Gcm,
    Cipher::Aes256Gcm,
    Cipher::Chacha20Poly1305,
];

impl Cipher {
    fn of_suite(suite: CipherSuite) -> Option<(Version, Cipher)> {
        use CipherSuite::*;
        Some(match suite {
            TLS13_AES_128_GCM_SHA256 => (Version::Tls13, Cipher::Aes128Gcm),
            TLS13_AES_256_GCM_SHA384 => (Version::Tls13, Cipher::Aes256Gcm),
            TLS13_CHACHA20_POLY1305_SHA256 => (Version::Tls13, Cipher::Chacha20Poly1305),
            TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256 | TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256 => {
                (Version::Tls12, Cipher::Aes128Gcm)
            }
            TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384 | TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384 => {
                (Version::Tls12, Cipher::Aes256Gcm)
            }
            TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256
            | TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256 => {
                (Version::Tls12, Cipher::Chacha20Poly1305)
            }
            _ => return None,
        })
    }

    fn index(self) -> usize {
        self as usize
    }

    fn name(self) -> &'static str {
        match self {
            Cipher::Aes128Gcm => "AES-128-GCM",
            Cipher::Aes256Gcm => "AES-256-GCM",
            Cipher::Chacha20Poly1305 => "ChaCha20-Poly1305",
        }
    }
}

/// `struct tls_crypto_info`.
#[repr(C)]
#[derive(Clone, Copy)]
struct InfoHeader {
    version: u16,
    cipher_type: u16,
}

/// `struct tls12_crypto_info_aes_gcm_128`.
#[repr(C)]
#[derive(Clone, Copy)]
struct AesGcm128Info {
    header: InfoHeader,
    iv: [u8; 8],
    key: [u8; 16],
    salt: [u8; 4],
    rec_seq: [u8; 8],
}

/// `struct tls12_crypto_info_aes_gcm_256`.
#[repr(C)]
#[derive(Clone, Copy)]
struct AesGcm256Info {
    header: InfoHeader,
    iv: [u8; 8],
    key: [u8; 32],
    salt: [u8; 4],
    rec_seq: [u8; 8],
}

/// `struct tls12_crypto_info_chacha20_poly1305` (its salt is empty).
#[repr(C)]
#[derive(Clone, Copy)]
struct Chacha20Poly1305Info {
    header: InfoHeader,
    iv: [u8; 12],
    key: [u8; 32],
    rec_seq: [u8; 8],
}

// The kernel checks `optlen` against these exact sizes.
const _: () = assert!(mem::size_of::<AesGcm128Info>() == 40);
const _: () = assert!(mem::size_of::<AesGcm256Info>() == 56);
const _: () = assert!(mem::size_of::<Chacha20Poly1305Info>() == 56);

/// Key material for one direction, as `setsockopt(SOL_TLS, TLS_TX/TLS_RX)`
/// takes it. Wiped when dropped.
enum CryptoInfo {
    Aes128(AesGcm128Info),
    Aes256(AesGcm256Info),
    Chacha(Chacha20Poly1305Info),
}

impl CryptoInfo {
    /// The kernel's form of rustls' secrets for one direction.
    ///
    /// `seq` is the sequence number of the next record. For TLS 1.2 with
    /// AES-GCM in the sending direction the 8-byte explicit nonce matters
    /// too: see [`tls12_gcm_explicit_iv`]. `sending` says which direction
    /// this is.
    fn new(
        version: Version,
        secrets: &ConnectionTrafficSecrets,
        seq: u64,
        sending: bool,
    ) -> io::Result<Self> {
        let rec_seq = seq.to_be_bytes();
        let gcm = |iv: &[u8]| -> ([u8; 4], [u8; 8]) {
            let mut salt = [0; 4];
            salt.copy_from_slice(&iv[..4]);
            let mut explicit = [0; 8];
            explicit.copy_from_slice(&iv[4..12]);
            if sending && version == Version::Tls12 {
                explicit = tls12_gcm_explicit_iv(explicit, seq);
            }
            (salt, explicit)
        };
        Ok(match secrets {
            ConnectionTrafficSecrets::Aes128Gcm { key, iv } => {
                let (salt, explicit) = gcm(iv.as_ref());
                let mut info = AesGcm128Info {
                    header: InfoHeader {
                        version: version.wire(),
                        cipher_type: TLS_CIPHER_AES_GCM_128,
                    },
                    iv: explicit,
                    key: [0; 16],
                    salt,
                    rec_seq,
                };
                info.key.copy_from_slice(key.as_ref());
                CryptoInfo::Aes128(info)
            }
            ConnectionTrafficSecrets::Aes256Gcm { key, iv } => {
                let (salt, explicit) = gcm(iv.as_ref());
                let mut info = AesGcm256Info {
                    header: InfoHeader {
                        version: version.wire(),
                        cipher_type: TLS_CIPHER_AES_GCM_256,
                    },
                    iv: explicit,
                    key: [0; 32],
                    salt,
                    rec_seq,
                };
                info.key.copy_from_slice(key.as_ref());
                CryptoInfo::Aes256(info)
            }
            ConnectionTrafficSecrets::Chacha20Poly1305 { key, iv } => {
                let mut info = Chacha20Poly1305Info {
                    header: InfoHeader {
                        version: version.wire(),
                        cipher_type: TLS_CIPHER_CHACHA20_POLY1305,
                    },
                    iv: [0; 12],
                    key: [0; 32],
                    rec_seq,
                };
                info.iv.copy_from_slice(iv.as_ref());
                info.key.copy_from_slice(key.as_ref());
                CryptoInfo::Chacha(info)
            }
            _ => {
                return Err(ktls_setup(
                    "rustls produced keys for a cipher the kernel is not given".into(),
                ))
            }
        })
    }

    /// A zero key for `cipher`, for the probe.
    #[cfg(unix)]
    fn dummy(version: Version, cipher: Cipher, key_byte: u8) -> Self {
        let header = |cipher_type| InfoHeader {
            version: version.wire(),
            cipher_type,
        };
        match cipher {
            Cipher::Aes128Gcm => CryptoInfo::Aes128(AesGcm128Info {
                header: header(TLS_CIPHER_AES_GCM_128),
                iv: [0; 8],
                key: [key_byte; 16],
                salt: [0; 4],
                rec_seq: [0; 8],
            }),
            Cipher::Aes256Gcm => CryptoInfo::Aes256(AesGcm256Info {
                header: header(TLS_CIPHER_AES_GCM_256),
                iv: [0; 8],
                key: [key_byte; 32],
                salt: [0; 4],
                rec_seq: [0; 8],
            }),
            Cipher::Chacha20Poly1305 => CryptoInfo::Chacha(Chacha20Poly1305Info {
                header: header(TLS_CIPHER_CHACHA20_POLY1305),
                iv: [0; 12],
                key: [key_byte; 32],
                rec_seq: [0; 8],
            }),
        }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        let (ptr, len): (*mut u8, usize) = match self {
            CryptoInfo::Aes128(i) => ((i as *mut AesGcm128Info).cast(), mem::size_of_val(i)),
            CryptoInfo::Aes256(i) => ((i as *mut AesGcm256Info).cast(), mem::size_of_val(i)),
            CryptoInfo::Chacha(i) => ((i as *mut Chacha20Poly1305Info).cast(), mem::size_of_val(i)),
        };
        // SAFETY: the structs are `repr(C)`, made of integers and byte arrays
        // with no padding (the sizes are asserted above), so every byte is
        // initialised and any byte pattern is valid.
        unsafe { std::slice::from_raw_parts_mut(ptr, len) }
    }

    /// The record sequence number in the struct.
    #[cfg(unix)]
    fn rec_seq(&mut self) -> u64 {
        let seq = match self {
            CryptoInfo::Aes128(i) => i.rec_seq,
            CryptoInfo::Aes256(i) => i.rec_seq,
            CryptoInfo::Chacha(i) => i.rec_seq,
        };
        u64::from_be_bytes(seq)
    }

    /// `setsockopt(fd, SOL_TLS, TLS_TX or TLS_RX, self)`.
    fn install(&mut self, fd: RawFd, sending: bool) -> io::Result<()> {
        let name = if sending { TLS_TX } else { TLS_RX };
        let bytes = self.bytes_mut();
        setsockopt(fd, SOL_TLS, name, bytes)
    }
}

impl Drop for CryptoInfo {
    fn drop(&mut self) {
        for b in self.bytes_mut() {
            // SAFETY: `b` is a valid, aligned `u8` in this struct. A volatile
            // write so that wiping the key is not optimised away.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(Ordering::SeqCst);
    }
}

/// The explicit nonce the kernel should start from when it takes over
/// sending on a TLS 1.2 AES-GCM connection on which rustls has already sent
/// `used` records with the same key.
///
/// The two count nonces differently. rustls builds the 8-byte explicit part
/// of each record's nonce as `iv XOR seq`; the kernel takes the value it is
/// given and adds one per record. Starting the kernel at rustls' `iv` would
/// therefore reuse the nonce of the first record rustls sent under this key
/// (the `Finished` message): with AES-GCM, two records under one key and one
/// nonce reveal the authentication key, after which anyone on the path can
/// forge records.
///
/// rustls' nonces `iv XOR 0 .. iv XOR (used - 1)` all differ from `iv` only
/// in the lowest `b` bits, where `2^b >= used`, so they lie in the aligned
/// block of `2^b` values that holds `iv`. The kernel starts at the first value
/// after that block and counts up, and would only come back to it after
/// `2^64 - 2^b` records; giong-tls stops at the cipher's limit of 2^24 long
/// before that. The explicit nonce is sent in every record, so the peer needs
/// nothing else.
fn tls12_gcm_explicit_iv(iv: [u8; 8], used: u64) -> [u8; 8] {
    if used == 0 {
        return iv;
    }
    // The smallest b with 2^b >= used.
    let bits = 64 - (used - 1).leading_zeros();
    let block = 1u64.checked_shl(bits).unwrap_or(0);
    let start = u64::from_be_bytes(iv) & !block.wrapping_sub(1);
    start.wrapping_add(block).to_be_bytes()
}

#[cfg(unix)]
fn setsockopt(fd: RawFd, level: libc::c_int, name: libc::c_int, value: &[u8]) -> io::Result<()> {
    // SAFETY: `value` is valid for reads of its length for the whole call.
    let res = unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            value.as_ptr().cast(),
            value.len() as libc::socklen_t,
        )
    };
    if res == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Attaches the kernel's `tls` upper-layer protocol to a connected TCP
/// socket. Until keys are installed it behaves like plain TCP.
#[cfg(unix)]
fn attach_ulp(fd: RawFd) -> io::Result<()> {
    setsockopt(fd, libc::IPPROTO_TCP, TCP_ULP, b"tls")
}

/// The key material the kernel holds for one direction, with the sequence
/// number of the next record.
#[cfg(unix)]
fn installed(fd: RawFd, cipher: Cipher, version: Version, sending: bool) -> io::Result<CryptoInfo> {
    let mut info = CryptoInfo::dummy(version, cipher, 0);
    let name = if sending { TLS_TX } else { TLS_RX };
    let bytes = info.bytes_mut();
    let mut len = bytes.len() as libc::socklen_t;
    // SAFETY: `bytes` is writable for `len` bytes for the whole call, and
    // `len` is a valid `socklen_t`. The kernel copies the key back too; the
    // struct is wiped when `info` is dropped.
    let res = unsafe { libc::getsockopt(fd, SOL_TLS, name, bytes.as_mut_ptr().cast(), &mut len) };
    if res != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

/// The sequence number of the next record the kernel will send.
#[cfg(unix)]
fn sent_records(fd: RawFd, cipher: Cipher, version: Version) -> io::Result<u64> {
    Ok(installed(fd, cipher, version, true)?.rec_seq())
}

/// Lets the kernel receive again after it took a record for a `KeyUpdate`
/// that was none.
///
/// Linux 6.14+ reads the first byte of every handshake record it decrypts,
/// and after a 24 (`KeyUpdate`) fails every receive with `EKEYEXPIRED` until
/// it is given keys. It does not join handshake messages, so the next piece
/// of a message split over records, which can start with any byte, stops it
/// too. giong-tls joins the messages, and gives the kernel the peer's new
/// keys as soon as a real `KeyUpdate` is complete; so when the kernel still
/// waits, the keys have not changed, and it gets back the ones it has, at the
/// sequence number it has reached.
#[cfg(unix)]
fn resume_receiving(fd: RawFd, cipher: Cipher, version: Version) -> io::Result<()> {
    installed(fd, cipher, version, false)?.install(fd, false)
}

/// A control message that sets the type of the record `sendmsg` sends.
#[cfg(unix)]
fn record_type_cmsg(record_type: u8) -> Vec<u8> {
    // SAFETY: CMSG_SPACE and CMSG_LEN only compute sizes.
    let (space, len) = unsafe { (libc::CMSG_SPACE(1) as usize, libc::CMSG_LEN(1) as usize) };
    // Aligned for `cmsghdr`, then copied out as bytes.
    let mut buf = vec![0u64; space.div_ceil(8)];
    // SAFETY: all-zero is a valid `msghdr`.
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_control = buf.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    // SAFETY: `buf` is aligned and holds `space` bytes, enough for one header
    // and one byte of data, so CMSG_FIRSTHDR is not null and both writes
    // stay inside it.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = SOL_TLS;
        (*cmsg).cmsg_type = TLS_SET_RECORD_TYPE;
        (*cmsg).cmsg_len = len as _;
        *libc::CMSG_DATA(cmsg) = record_type;
    }
    // SAFETY: `buf` holds at least `space` initialised bytes.
    unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), space) }.to_vec()
}

/// Sends one whole record of the given type through the kernel without
/// waiting: `Ok(true)` if the socket took it, `Ok(false)` if it has no room
/// now (nothing was sent).
#[cfg(unix)]
fn send_record_now(fd: RawFd, record_type: u8, data: &[u8]) -> io::Result<bool> {
    let mut control = record_type_cmsg(record_type);
    let mut iov = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    // SAFETY: all-zero is a valid `msghdr`.
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = control.len() as _;
    loop {
        // SAFETY: `msg` points at `iov`, `data` and `control`, which live
        // until the call returns, with their true lengths; the kernel only
        // reads `data`.
        let n = unsafe { libc::sendmsg(fd, &msg, libc::MSG_DONTWAIT | crate::sys::NO_SIGNAL) };
        if n >= 0 {
            return if n as usize == data.len() {
                Ok(true)
            } else {
                Err(unexpected(&format!(
                    "the kernel sent {n} of the {} bytes of a TLS record",
                    data.len()
                )))
            };
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(err),
        }
    }
}

/// Reads the record the kernel holds back after a receive failed with `EIO`
/// (a record that is not application data, which the kernel only returns to
/// a `recvmsg` with room for its type).
///
/// It does not wait: the kernel has already decrypted the record and keeps
/// it at the head of the stream. No other receive can run at the same time:
/// a multishot receive ends with the error that brought us here, and only
/// one task receives on a `TlsStream`. Returns `WouldBlock` if there is no
/// such record after all, in which case the `EIO` was something else.
#[cfg(unix)]
fn recv_record(fd: RawFd) -> io::Result<(u8, Vec<u8>)> {
    let mut data = vec![0u8; MAX_PLAINTEXT + 256];
    let mut control = [0u64; 8];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: data.len(),
    };
    // SAFETY: all-zero is a valid `msghdr`.
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = mem::size_of_val(&control) as _;
    let n = loop {
        // SAFETY: `msg` points at `iov`, `data` and `control`, which live
        // until the call returns, with their true lengths.
        let n = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_DONTWAIT) };
        if n >= 0 {
            break n as usize;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    };
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(unexpected("the kernel cut the TLS record type short"));
    }
    let mut record_type = APPLICATION_DATA;
    // SAFETY: the kernel filled `msg_controllen` bytes of `control` with
    // complete control messages; the CMSG_* macros walk them within it.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == SOL_TLS && (*cmsg).cmsg_type == TLS_GET_RECORD_TYPE {
                record_type = *libc::CMSG_DATA(cmsg);
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    data.truncate(n);
    Ok((record_type, data))
}

/// Windows has no kernel TLS: [`probe`] says so, no plan tries it, and
/// these calls, which only a connection handed to the kernel makes, fail.
#[cfg(windows)]
fn no_ktls() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "Windows has no kernel TLS")
}

#[cfg(windows)]
fn setsockopt(_: RawFd, _: libc::c_int, _: libc::c_int, _: &[u8]) -> io::Result<()> {
    Err(no_ktls())
}

#[cfg(windows)]
fn attach_ulp(_: RawFd) -> io::Result<()> {
    Err(no_ktls())
}

#[cfg(windows)]
fn sent_records(_: RawFd, _: Cipher, _: Version) -> io::Result<u64> {
    Err(no_ktls())
}

#[cfg(windows)]
fn resume_receiving(_: RawFd, _: Cipher, _: Version) -> io::Result<()> {
    Err(no_ktls())
}

/// Never sent: no connection reaches the kernel on Windows.
#[cfg(windows)]
fn record_type_cmsg(_: u8) -> Vec<u8> {
    Vec::new()
}

#[cfg(windows)]
fn send_record_now(_: RawFd, _: u8, _: &[u8]) -> io::Result<bool> {
    Err(no_ktls())
}

#[cfg(windows)]
fn recv_record(_: RawFd) -> io::Result<(u8, Vec<u8>)> {
    Err(no_ktls())
}

fn unexpected(what: &str) -> io::Error {
    coded(
        Code::Unexpected,
        what.to_string(),
        "this is a bug in giong-tls or the kernel; please report it at \
         https://github.com/giong-run/Giong/issues with giong_tls::ktls_support().",
    )
}

fn ktls_unavailable(why: String) -> io::Error {
    coded(
        Code::KtlsUnavailable,
        format!("kernel TLS cannot be used: {why}"),
        "load the kernel's tls module (`modprobe tls` on the host), or use Ktls::Auto, \
         which keeps such connections in the process.",
    )
}

fn ktls_setup(why: String) -> io::Error {
    coded(
        Code::KtlsSetup,
        format!("the kernel refused the TLS keys after the handshake: {why}"),
        "the connection is closed; open a new one. If it keeps happening, use Ktls::Off and \
         report it with giong_tls::ktls_support().",
    )
}

// ----------------------------------------------------------------- probe

/// What the running kernel can do for kernel TLS, probed once per process:
/// see [`ktls_support`].
///
/// Its [`Display`](fmt::Display) form is one line for a log:
///
/// ```text
/// kTLS available: TLS 1.2 AES-128-GCM AES-256-GCM ChaCha20-Poly1305, TLS 1.3 AES-128-GCM AES-256-GCM ChaCha20-Poly1305, key updates yes
/// kTLS unavailable: the kernel has no tls module and cannot load one here (ENOENT); load it with `modprobe tls`
/// ```
#[derive(Clone, Debug)]
pub struct KtlsSupport {
    unavailable: Option<String>,
    /// `[version][cipher]`: the kernel takes keys in both directions.
    ciphers: [[bool; 3]; 2],
    key_update: bool,
}

impl KtlsSupport {
    fn unavailable(why: String) -> Self {
        KtlsSupport {
            unavailable: Some(why),
            ciphers: [[false; 3]; 2],
            key_update: false,
        }
    }

    /// `true` if sockets take the kernel's `tls` protocol.
    pub fn is_available(&self) -> bool {
        self.unavailable.is_none()
    }

    /// Why kernel TLS is not available, if it is not.
    pub fn unavailable_reason(&self) -> Option<&str> {
        self.unavailable.as_deref()
    }

    /// `true` if the kernel encrypts and decrypts `suite`.
    ///
    /// Needs the `unstable-rustls` feature: `suite` is the rustls type
    /// (outside the semver promise, see [`rustls`](crate::rustls)). The
    /// [`Display`](fmt::Display) form lists the same without it.
    #[cfg(feature = "unstable-rustls")]
    pub fn supports(&self, suite: CipherSuite) -> bool {
        match Cipher::of_suite(suite) {
            Some((version, cipher)) => self.has(version, cipher),
            None => false,
        }
    }

    /// `true` if the kernel takes new TLS 1.3 keys on a live connection, as
    /// a `KeyUpdate` requires (Linux 6.14 and newer).
    pub fn key_update(&self) -> bool {
        self.key_update
    }

    fn has(&self, version: Version, cipher: Cipher) -> bool {
        self.ciphers[(version == Version::Tls13) as usize][cipher.index()]
    }
}

impl fmt::Display for KtlsSupport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(why) = &self.unavailable {
            return write!(f, "kTLS unavailable: {why}");
        }
        f.write_str("kTLS available:")?;
        for (i, version) in [Version::Tls12, Version::Tls13].into_iter().enumerate() {
            f.write_str(if i == 0 { " " } else { ", " })?;
            f.write_str(version.name())?;
            let mut any = false;
            for cipher in CIPHERS {
                if self.has(version, cipher) {
                    write!(f, " {}", cipher.name())?;
                    any = true;
                }
            }
            if !any {
                f.write_str(" none")?;
            }
        }
        write!(
            f,
            ", key updates {}",
            if self.key_update {
                "yes"
            } else {
                "no (Linux 6.14+)"
            }
        )
    }
}

/// What the running kernel can do for kernel TLS. Probed the first time it
/// is needed, on throwaway loopback sockets, and remembered for the process.
/// While no such socket can be opened, as when the process is out of file
/// descriptors, it is unavailable for that reason, and the next call probes
/// again.
pub fn ktls_support() -> &'static KtlsSupport {
    static SUPPORT: OnceLock<KtlsSupport> = OnceLock::new();
    if let Some(support) = SUPPORT.get() {
        return support;
    }
    match probe() {
        Ok(support) => SUPPORT.get_or_init(|| support),
        Err(e) => not_probed(&e),
    }
}

/// The answer while the kernel cannot be asked. It has to live as long as the
/// process, as the kernel's own does, so there is one for each error, however
/// often that comes.
#[cold]
fn not_probed(e: &io::Error) -> &'static KtlsSupport {
    static ANSWERS: Mutex<Vec<(Option<i32>, &'static KtlsSupport)>> = Mutex::new(Vec::new());
    let mut answers = ANSWERS.lock().unwrap_or_else(PoisonError::into_inner);
    let code = e.raw_os_error();
    if let Some((_, support)) = answers.iter().find(|(c, _)| *c == code) {
        return support;
    }
    let support: &'static KtlsSupport = Box::leak(Box::new(KtlsSupport::unavailable(format!(
        "cannot open a loopback socket to probe the kernel ({e})"
    ))));
    answers.push((code, support));
    support
}

/// Windows has no kernel TLS.
#[cfg(windows)]
fn probe() -> io::Result<KtlsSupport> {
    Ok(KtlsSupport::unavailable("Windows has no kernel TLS".into()))
}

/// Asks the kernel. An error is not its answer: there was no socket to ask it
/// with.
#[cfg(unix)]
fn probe() -> io::Result<KtlsSupport> {
    if let Some(why) = kernel_known_bad() {
        return Ok(KtlsSupport::unavailable(why));
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .or_else(|e| std::net::TcpListener::bind("[::1]:0").map_err(|_| e))?;
    let pair = || -> io::Result<(std::net::TcpStream, std::net::TcpStream)> {
        let a = std::net::TcpStream::connect(listener.local_addr()?)?;
        let (b, _) = listener.accept()?;
        Ok((a, b))
    };
    let (a, _b) = pair()?;
    if let Err(e) = attach_ulp(a.as_raw_fd()) {
        return Ok(KtlsSupport::unavailable(match e.raw_os_error() {
            Some(libc::ENOENT) => "the kernel has no tls module and cannot load one here \
                                   (ENOENT); load it on the host with `modprobe tls`"
                .to_string(),
            Some(libc::ENOPROTOOPT) => {
                "this kernel has no TCP upper-layer protocols (ENOPROTOOPT)".to_string()
            }
            _ => format!("the socket refused the tls protocol ({e})"),
        }));
    }
    // One fresh connection per attempt: keys can be set once per socket
    // (before Linux 6.14), and a failure may leave the socket unusable.
    // `None`: the kernel does not take them.
    let attempt = |version: Version, cipher: Cipher| -> io::Result<Option<std::net::TcpStream>> {
        let (a, _b) = pair()?;
        let fd = a.as_raw_fd();
        let taken = attach_ulp(fd)
            .and_then(|()| CryptoInfo::dummy(version, cipher, 1).install(fd, true))
            .and_then(|()| CryptoInfo::dummy(version, cipher, 1).install(fd, false));
        Ok(taken.is_ok().then_some(a))
    };
    let mut support = KtlsSupport {
        unavailable: None,
        ciphers: [[false; 3]; 2],
        key_update: false,
    };
    for (v, version) in [Version::Tls12, Version::Tls13].into_iter().enumerate() {
        for cipher in CIPHERS {
            support.ciphers[v][cipher.index()] = attempt(version, cipher)?.is_some();
        }
    }
    // Linux 6.14 accepts a second TLS 1.3 key on a socket (a key update);
    // older kernels answer EBUSY.
    for cipher in CIPHERS {
        if support.has(Version::Tls13, cipher) {
            if let Some(a) = attempt(Version::Tls13, cipher)? {
                let fd = a.as_raw_fd();
                support.key_update = CryptoInfo::dummy(Version::Tls13, cipher, 2)
                    .install(fd, true)
                    .and_then(|()| CryptoInfo::dummy(Version::Tls13, cipher, 2).install(fd, false))
                    .is_ok();
            }
            break;
        }
    }
    Ok(support)
}

/// The release of the running kernel (`uname -r`).
#[cfg(unix)]
fn kernel_release() -> Option<String> {
    // SAFETY: all-zero is a valid `utsname`; `uname` fills it.
    let mut name: libc::utsname = unsafe { mem::zeroed() };
    // SAFETY: a valid pointer to a `utsname`.
    if unsafe { libc::uname(&mut name) } != 0 {
        return None;
    }
    // SAFETY: the kernel NUL-terminates `release` within the array.
    let release = unsafe { std::ffi::CStr::from_ptr(name.release.as_ptr()) };
    Some(release.to_string_lossy().into_owned())
}

/// `(major, minor)` of a kernel release such as `6.0.19-060019-generic`.
#[cfg(unix)]
fn major_minor(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Why kernel TLS must not be used on this kernel, if it is one whose
/// kernel TLS giong-tls knows to be broken.
#[cfg(unix)]
fn kernel_known_bad() -> Option<String> {
    let release = kernel_release()?;
    match major_minor(&release)? {
        // Linux 6.0 rewrote the receive path; giong-tls' tests crash its last
        // release (6.0.19) when a connection closes with data queued, and it
        // returns the wrong length for alert records. 6.1 has the fixes, and
        // 6.0 is no longer maintained.
        (6, 0) => Some(format!(
            "Linux 6.0 ({release}) has kernel TLS bugs giong-tls cannot work around (closing \
             a connection can crash the kernel); use Linux 6.1 or newer"
        )),
        _ => None,
    }
}

/// Kernel-side counters for this process: see [`ktls_stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct KtlsStats {
    /// Connections whose keys went to the kernel after the handshake.
    pub offloaded: u64,
    /// Connections set up with `Ktls::Auto` that stayed in the process
    /// because the kernel or the stream could not take them.
    pub stayed_in_process: u64,
    /// Key updates on connections encrypted by the kernel, in either
    /// direction.
    pub key_updates: u64,
}

static OFFLOADED: AtomicU64 = AtomicU64::new(0);
static STAYED: AtomicU64 = AtomicU64::new(0);
static KEY_UPDATES: AtomicU64 = AtomicU64::new(0);

/// How many connections in this process went to kernel TLS, how many
/// stayed in the process under `Ktls::Auto`, and how many key updates the
/// kernel took.
pub fn ktls_stats() -> KtlsStats {
    KtlsStats {
        offloaded: OFFLOADED.load(Ordering::Relaxed),
        stayed_in_process: STAYED.load(Ordering::Relaxed),
        key_updates: KEY_UPDATES.load(Ordering::Relaxed),
    }
}

// ------------------------------------------------------------------ plan

/// What an acceptor or connector does about kTLS, decided once from its
/// configuration and [`ktls_support`].
#[derive(Clone, Debug)]
pub(crate) enum Plan {
    /// Every connection stays in the process.
    Off,
    /// Try kTLS on each connection; `required` turns a stream that cannot
    /// take it into an error instead of a connection in the process.
    Try { required: bool },
    /// `Ktls::Auto` on a machine or configuration kTLS cannot serve.
    Unavailable(Arc<str>),
}

impl Plan {
    /// `early_data`: the configuration allows 0-RTT data, which the
    /// handshake for kTLS does not handle.
    pub(crate) fn new(mode: Ktls, provider: &CryptoProvider, early_data: bool) -> io::Result<Self> {
        if mode == Ktls::Off {
            return Ok(Plan::Off);
        }
        let required = mode == Ktls::Required;
        let checked = if early_data {
            Err(
                "the configuration allows 0-RTT (early) data; set max_early_data_size to 0 \
                 (server) or enable_early_data to false (client)"
                    .to_string(),
            )
        } else {
            eligible(provider, ktls_support(), required)
        };
        match checked {
            Ok(()) => Ok(Plan::Try { required }),
            Err(why) if required => Err(ktls_unavailable(why)),
            Err(why) => Ok(Plan::Unavailable(why.into())),
        }
    }

    /// Why `Ktls::Auto` keeps every connection in the process, if it does.
    pub(crate) fn unavailable(&self) -> Option<&str> {
        match self {
            Plan::Unavailable(why) => Some(why),
            _ => None,
        }
    }

    /// `true` if connections try the kernel.
    pub(crate) fn tries(&self) -> bool {
        matches!(self, Plan::Try { .. })
    }

    /// Counts a connection that stays in the process although kTLS was
    /// asked for.
    pub(crate) fn stayed(&self) {
        if !matches!(self, Plan::Off) {
            STAYED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// `Ok` if the kernel can take every connection made with a configuration
/// using `provider`, otherwise why not.
fn eligible(
    provider: &CryptoProvider,
    support: &KtlsSupport,
    required: bool,
) -> Result<(), String> {
    if let Some(why) = support.unavailable_reason() {
        return Err(why.to_string());
    }
    let mut tls13 = false;
    for suite in &provider.cipher_suites {
        let name = suite.suite();
        match Cipher::of_suite(name) {
            Some((version, cipher)) if support.has(version, cipher) => {
                tls13 |= version == Version::Tls13;
            }
            Some((version, cipher)) => {
                return Err(format!(
                    "the kernel cannot encrypt {} for {} ({name:?} is allowed by the \
                     configuration)",
                    cipher.name(),
                    version.name()
                ))
            }
            None => {
                return Err(format!(
                    "the kernel has no cipher for {name:?}, which the configuration allows"
                ))
            }
        }
    }
    if tls13 && !support.key_update && !required {
        return Err(
            "this kernel cannot take new TLS 1.3 keys on a live connection (that \
                    needs Linux 6.14), so a peer's KeyUpdate would end the connection; \
                    Ktls::Required accepts that"
                .to_string(),
        );
    }
    Ok(())
}

// ------------------------------------------------------------- handshake

/// The two sides of rustls' unbuffered API, driven by one handshake loop.
trait Unbuffered {
    type Data;
    fn common(&self) -> &UnbufferedConnectionCommon<Self::Data>;
    fn process<'c, 'i>(
        &'c mut self,
        incoming: &'i mut [u8],
    ) -> UnbufferedStatus<'c, 'i, Self::Data>;
    fn into_kernel(self) -> Result<(ExtractedSecrets, Side), rustls::Error>;
}

impl Unbuffered for UnbufferedServerConnection {
    type Data = ServerConnectionData;
    fn common(&self) -> &UnbufferedConnectionCommon<ServerConnectionData> {
        self
    }
    fn process<'c, 'i>(
        &'c mut self,
        incoming: &'i mut [u8],
    ) -> UnbufferedStatus<'c, 'i, ServerConnectionData> {
        self.process_tls_records(incoming)
    }
    fn into_kernel(self) -> Result<(ExtractedSecrets, Side), rustls::Error> {
        let (secrets, conn) = self.dangerous_into_kernel_connection()?;
        Ok((secrets, Side::Server(conn)))
    }
}

impl Unbuffered for UnbufferedClientConnection {
    type Data = ClientConnectionData;
    fn common(&self) -> &UnbufferedConnectionCommon<ClientConnectionData> {
        self
    }
    fn process<'c, 'i>(
        &'c mut self,
        incoming: &'i mut [u8],
    ) -> UnbufferedStatus<'c, 'i, ClientConnectionData> {
        self.process_tls_records(incoming)
    }
    fn into_kernel(self) -> Result<(ExtractedSecrets, Side), rustls::Error> {
        let (secrets, conn) = self.dangerous_into_kernel_connection()?;
        Ok((secrets, Side::Client(conn)))
    }
}

/// rustls' half of a connection the kernel encrypts.
enum Side {
    Client(KernelConnection<ClientConnectionData>),
    Server(KernelConnection<ServerConnectionData>),
}

impl Side {
    fn update_secret(
        &mut self,
        sending: bool,
    ) -> Result<(u64, ConnectionTrafficSecrets), rustls::Error> {
        match (self, sending) {
            (Side::Client(c), true) => c.update_tx_secret(),
            (Side::Client(c), false) => c.update_rx_secret(),
            (Side::Server(c), true) => c.update_tx_secret(),
            (Side::Server(c), false) => c.update_rx_secret(),
        }
    }
}

/// What the handshake settled, kept for the accessors of `TlsStream`.
pub(crate) struct Negotiated {
    pub(crate) alpn: Option<Vec<u8>>,
    pub(crate) peer_certificates: Option<Vec<CertificateDer<'static>>>,
    pub(crate) resumed: bool,
}

/// What the stream owns once the kernel encrypts the connection.
pub(crate) struct Kernel {
    side: Side,
    pub(crate) negotiated: Negotiated,
    version: Version,
    cipher: Cipher,
    can_update_keys: bool,
    /// Rekey (TLS 1.3) or stop (TLS 1.2) once the kernel's sending sequence
    /// number reaches this.
    record_limit: u64,
    /// The kernel's sequence number when it was last read, and an upper
    /// bound on the records sent since.
    sent_base: u64,
    sent_since: u64,
    /// Part of a post-handshake handshake message spread over records.
    handshake: Vec<u8>,
    warnings_left: u8,
    renegotiations_left: u8,
    key_update_requests_left: u8,
    /// The peer asked for a `KeyUpdate` and has not had it yet.
    key_update_owed: bool,
    /// What ended receiving, for every later `recv`.
    recv_failed: Option<String>,
}

/// Records of slack before the confidentiality limit, so that one write
/// (at most this many records, see `records_for`) never crosses it.
const LIMIT_MARGIN: u64 = 1 << 16;
/// rustls' limit on consecutive key update requests (from BoringSSL).
const KEY_UPDATE_REQUESTS: u8 = 32;

/// An upper bound on the records the kernel makes of one `send` of `len`
/// bytes: full records, a short one, and one more if the send is split.
fn records_for(len: usize) -> u64 {
    (len / MAX_PLAINTEXT) as u64 + 2
}

/// A byte buffer `TcpStream::read` fills up to `limit` bytes, no more.
struct Window {
    buf: Vec<u8>,
    limit: usize,
}

// SAFETY: `buf` is a heap allocation of at least `limit` bytes that does not
// move with the `Window`; the kernel writes at most `limit` bytes, and
// `set_init(n)` only marks bytes it wrote as initialised.
unsafe impl giong::IoBuf for Window {
    fn as_ptr(&self) -> *const u8 {
        self.buf.as_ptr()
    }
    fn len(&self) -> usize {
        self.buf.len()
    }
}

// SAFETY: see above.
unsafe impl giong::IoBufMut for Window {
    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.buf.as_mut_ptr()
    }
    fn capacity(&self) -> usize {
        self.limit
    }
    unsafe fn set_init(&mut self, n: usize) {
        debug_assert!(n <= self.limit);
        self.buf.set_len(n);
    }
}

impl Window {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::with_capacity(limit),
            limit,
        }
    }
}

/// How the handshake ended.
pub(crate) enum Outcome {
    /// The kernel encrypts the connection.
    Kernel(Box<TlsStream>),
    /// The stream cannot take kTLS (`recv` was already used on it, or the
    /// socket refused the `tls` protocol); nothing was sent or received.
    /// `Auto` goes on with TLS in the process.
    Declined(TcpStream, io::Error),
}

/// The server or client connection, before the handshake.
pub(crate) enum Start {
    /// The configuration, those to choose from by the ClientHello if it
    /// depends on that (see [`crate::which_config`]), and the certificates
    /// if an ACME client keeps them (see [`crate::acme`]).
    Server(
        Arc<ServerConfig>,
        Option<Arc<crate::ByHello>>,
        Option<crate::Certificates>,
    ),
    Client(Arc<ClientConfig>, ServerName<'static>),
}

/// Runs the handshake for kTLS, then hands the keys to the kernel.
pub(crate) async fn handshake(
    tcp: TcpStream,
    start: Start,
    limit: Duration,
) -> io::Result<Outcome> {
    if recv_was_used(&tcp).await? {
        return Ok(Outcome::Declined(
            tcp,
            ktls_unavailable("TcpStream::recv was used on this stream before the handshake".into()),
        ));
    }
    if let Err(e) = attach_ulp(tcp.as_raw_fd()) {
        return Ok(Outcome::Declined(
            tcp,
            ktls_unavailable(format!("the socket refused the tls protocol ({e})")),
        ));
    }
    // Each receive stops at the end of a record, with the next ones still
    // queued: a short receive does not mean the socket is empty.
    tcp.recv_stops_short();
    let run = async {
        match start {
            Start::Server(config, by_hello, kept) => {
                let mut handshake = Handshake::new(&tcp);
                let config = match by_hello {
                    // The configuration depends on the ClientHello: read it
                    // first, as the handshake would.
                    Some(by_hello) => {
                        handshake.read(MAX_RECORD).await?;
                        while crate::hello_goes_on(&handshake.incoming) {
                            handshake.read(MAX_RECORD).await?;
                        }
                        by_hello[crate::which_config(&handshake.incoming)].clone()
                    }
                    None => config,
                };
                let config = match kept {
                    Some(kept) => handshake.check(&kept).await?.unwrap_or(config),
                    None => config,
                };
                let conn = UnbufferedServerConnection::new(config).map_err(tls_error)?;
                handshake.run(conn).await
            }
            Start::Client(config, name) => {
                let conn = UnbufferedClientConnection::new(config, name).map_err(tls_error)?;
                Handshake::new(&tcp).run(conn).await
            }
        }
    };
    let done = match timeout(limit, run).await {
        Ok(done) => done?,
        Err(_) => return Err(crate::handshake_timed_out(limit)),
    };
    let Done {
        kernel,
        plain,
        peer_closed,
    } = done;
    OFFLOADED.fetch_add(1, Ordering::Relaxed);
    Ok(Outcome::Kernel(Box::new(TlsStream::kernel(
        tcp,
        kernel,
        plain,
        peer_closed,
    ))))
}

/// `true` if `TcpStream::recv` was used on `tcp`: the runtime may then hold
/// bytes the kernel would never see, so the kernel cannot take the stream.
///
/// The handshake reads with one-off reads, so that nothing is taken from the
/// socket after the last record rustls needs; `read` refuses to run after
/// `recv`, and says so the first time it is polled. That first poll is all
/// this does: a read of nothing that has not finished by then is dropped,
/// which takes nothing from the socket (waiting for it would wait for the
/// peer, which on a client waits for us).
async fn recv_was_used(tcp: &TcpStream) -> io::Result<bool> {
    let mut read = std::pin::pin!(tcp.read(Window::new(0)));
    let first = std::future::poll_fn(|cx| std::task::Poll::Ready(read.as_mut().poll(cx))).await;
    match first {
        std::task::Poll::Ready((Err(e), _)) if giong::error::code(&e) == Some(Code::MixedReads) => {
            Ok(true)
        }
        std::task::Poll::Ready((Err(e), _)) => Err(e),
        _ => Ok(false),
    }
}

struct Handshake<'a> {
    tcp: &'a TcpStream,
    /// Received bytes rustls has not used up yet.
    incoming: Vec<u8>,
    /// Where the bytes received so far end in the peer's record stream.
    framing: Framing,
    /// Encoded records waiting to be sent.
    out: Vec<u8>,
    /// Application data that arrived before the keys went to the kernel.
    plain: Vec<u8>,
    peer_closed: bool,
    /// `true` once this side has sent something: from then on the peer may
    /// hold traffic keys, and a read takes one record at most (see
    /// [`read_limit`](Self::read_limit)).
    sent: bool,
}

struct Done {
    kernel: Kernel,
    plain: Vec<u8>,
    peer_closed: bool,
}

/// What to do after handling one state, once the borrows of it are over.
enum Step {
    Again,
    Send,
    /// Read whatever arrives (during the handshake).
    Read,
    Finished,
}

impl<'a> Handshake<'a> {
    fn new(tcp: &'a TcpStream) -> Self {
        Self {
            tcp,
            incoming: Vec::new(),
            framing: Framing::default(),
            out: Vec::new(),
            plain: Vec::new(),
            peer_closed: false,
            sent: false,
        }
    }

    /// How much the next read of the handshake may take.
    ///
    /// Until this side has sent anything the peer has no keys but the ones
    /// of its first flight, and a read takes what is there. After that a
    /// read ends with the record in progress (its header, then its body), so
    /// that no record after the peer's last handshake record is ever read
    /// here: it stays in the socket, for the kernel. rustls must not see
    /// one. It would take a `KeyUpdate` that asks for ours, move to its next
    /// sending key and keep the answer for its next write, which never
    /// comes: the kernel would send under a key the peer does not expect.
    fn read_limit(&self) -> usize {
        if !self.sent {
            return MAX_RECORD;
        }
        match self.framing.to_boundary() {
            0 => 5,
            n => n,
        }
    }

    /// Reads the whole ClientHello, and gives the configuration that
    /// answers it if it is a certificate authority's check.
    async fn check(&mut self, kept: &crate::Certificates) -> io::Result<Option<Arc<ServerConfig>>> {
        loop {
            match crate::acme::read_hello(&self.incoming) {
                crate::acme::Hello::Incomplete => self.read(MAX_RECORD).await?,
                hello => return crate::acme::config_for(kept, &hello),
            }
        }
    }

    async fn run<C: Unbuffered>(mut self, mut conn: C) -> io::Result<Done> {
        loop {
            let step = match self.step(&mut conn) {
                Ok(step) => step,
                Err(e) => {
                    self.send_alert(&mut conn).await;
                    return Err(e);
                }
            };
            match step {
                Step::Again => {}
                Step::Send => self.send().await?,
                Step::Read => self.read(self.read_limit()).await?,
                Step::Finished => {
                    // The handshake is over. Bytes left over came with a
                    // read made before this side sent anything (see
                    // `read_limit`): the start of a record the handshake
                    // did not need, or of a handshake message spread over
                    // records whose next record has not arrived. Read
                    // exactly up to the end of that record (or the next
                    // one's header), so that the kernel starts at a record
                    // boundary.
                    let need = match self.framing.to_boundary() {
                        _ if self.incoming.is_empty() => break,
                        0 => 5,
                        n => n,
                    };
                    self.read(need).await?;
                }
            }
        }
        self.into_kernel(conn)
    }

    /// Handles one state of the connection.
    fn step<C: Unbuffered>(&mut self, conn: &mut C) -> io::Result<Step> {
        let status = conn.process(&mut self.incoming);
        let mut discard = status.discard;
        let state = status.state.map_err(tls_error)?;
        let step = match state {
            ConnectionState::EncodeTlsData(mut data) => {
                let at = self.out.len();
                // Asked with no room first: rustls then says how much
                // the record needs and keeps it, and exactly that much
                // is made instead of a whole record's worth of zeros.
                let encoded = match data.encode(&mut self.out[at..]) {
                    Err(EncodeError::InsufficientSize(s)) => {
                        self.out.resize(at + s.required_size, 0);
                        data.encode(&mut self.out[at..])
                    }
                    other => other,
                };
                match encoded {
                    Ok(n) => self.out.truncate(at + n),
                    Err(e) => {
                        self.out.truncate(at);
                        return Err(unexpected(&format!("rustls: {e}")));
                    }
                }
                Step::Again
            }
            ConnectionState::TransmitTlsData(data) => {
                // The bytes are in `out` and go out before anything else.
                data.done();
                Step::Send
            }
            ConnectionState::ReadTraffic(mut data) => {
                while let Some(record) = data.next_record() {
                    let record = record.map_err(tls_error)?;
                    discard += record.discard;
                    self.plain.extend_from_slice(record.payload);
                }
                Step::Again
            }
            ConnectionState::BlockedHandshake => Step::Read,
            ConnectionState::WriteTraffic(_) => Step::Finished,
            ConnectionState::PeerClosed => {
                self.peer_closed = true;
                Step::Again
            }
            ConnectionState::Closed => Step::Finished,
            ConnectionState::ReadEarlyData(_) => {
                return Err(coded(
                    Code::TlsProtocol,
                    "the client sent 0-RTT (early) data, which giong-tls does not accept",
                    "set max_early_data_size to 0 in the rustls ServerConfig given to \
                     TlsAcceptor::from_rustls: 0-RTT data can be replayed.",
                ))
            }
            other => return Err(unexpected(&format!("rustls state {other:?}"))),
        };
        self.incoming.drain(..discard);
        // rustls 0.23 offers WriteTraffic as soon as this side may send, which
        // for a TLS 1.3 server is before the client's Finished.
        if matches!(step, Step::Finished) && conn.common().is_handshaking() {
            return Ok(Step::Read);
        }
        Ok(step)
    }

    async fn send(&mut self) -> io::Result<()> {
        let out = mem::take(&mut self.out);
        self.sent = true;
        let (res, mut out) = self.tcp.write_all(out).await;
        res?;
        out.clear();
        self.out = out;
        Ok(())
    }

    /// One read of at most `limit` bytes, appended to `incoming`.
    async fn read(&mut self, limit: usize) -> io::Result<()> {
        if self.incoming.len() + limit > MAX_INCOMING {
            return Err(coded(
                Code::TlsProtocol,
                "the peer sent more handshake data than a handshake needs",
                "check that the other side speaks TLS on this port.",
            ));
        }
        let (res, window) = self.tcp.read(Window::new(limit)).await;
        if res? == 0 {
            return Err(crate::handshake_eof());
        }
        self.framing.feed(&window.buf)?;
        self.incoming.extend_from_slice(&window.buf);
        Ok(())
    }

    /// Sends the alert rustls queued for the error that ended the
    /// handshake, if it did. Best effort.
    async fn send_alert<C: Unbuffered>(&mut self, conn: &mut C) {
        self.out.clear();
        for _ in 0..4 {
            match self.step(conn) {
                Ok(Step::Again) => {}
                Ok(Step::Send) => {
                    let _ = self.send().await;
                    return;
                }
                _ => return,
            }
        }
    }

    fn into_kernel<C: Unbuffered>(self, conn: C) -> io::Result<Done> {
        let common = conn.common();
        let negotiated = Negotiated {
            alpn: common.alpn_protocol().map(<[u8]>::to_vec),
            peer_certificates: common.peer_certificates().map(<[_]>::to_vec),
            resumed: common.handshake_kind() == Some(HandshakeKind::Resumed),
        };
        crate::observed::count(common.negotiated_key_exchange_group().map(|g| g.name()));
        let suite = common
            .negotiated_cipher_suite()
            .ok_or_else(|| unexpected("no cipher suite after the handshake"))?;
        let (version, cipher) = Cipher::of_suite(suite.suite())
            .ok_or_else(|| ktls_setup(format!("no kernel cipher for {:?}", suite.suite())))?;
        let record_limit = confidentiality_limit(&suite).saturating_sub(LIMIT_MARGIN);
        let (secrets, side) = conn
            .into_kernel()
            .map_err(|e| ktls_setup(format!("rustls would not hand over the keys: {e}")))?;
        let fd = self.tcp.as_raw_fd();
        let (tx_seq, tx) = &secrets.tx;
        let (rx_seq, rx) = &secrets.rx;
        let tx_seq = *tx_seq;
        CryptoInfo::new(version, tx, tx_seq, true)?
            .install(fd, true)
            .map_err(|e| ktls_setup(format!("TLS_TX: {e}")))?;
        CryptoInfo::new(version, rx, *rx_seq, false)?
            .install(fd, false)
            .map_err(|e| ktls_setup(format!("TLS_RX: {e}")))?;
        drop(secrets);
        if version == Version::Tls13 {
            // A hint, not a promise: rustls and the common TLS libraries do
            // not pad records, and when a record is padded, or is not data,
            // the kernel decrypts it again the slow way. Older kernels do
            // not know the option, which changes nothing.
            let _ = setsockopt(fd, SOL_TLS, TLS_RX_EXPECT_NO_PAD, &1u32.to_ne_bytes());
        }
        Ok(Done {
            kernel: Kernel {
                side,
                negotiated,
                version,
                cipher,
                can_update_keys: version == Version::Tls13 && ktls_support().key_update,
                record_limit,
                sent_base: tx_seq,
                sent_since: 0,
                handshake: Vec::new(),
                warnings_left: 4,
                renegotiations_left: 1,
                key_update_requests_left: KEY_UPDATE_REQUESTS,
                key_update_owed: false,
                recv_failed: None,
            },
            plain: self.plain,
            peer_closed: self.peer_closed,
        })
    }
}

/// Where the bytes read so far end in the peer's record stream, worked out
/// from the bytes as they arrive. rustls decrypts records in place and
/// moves the fragments of a handshake message together, so the bytes it
/// leaves in `incoming` no longer show the record headers.
#[derive(Debug, Default)]
struct Framing {
    /// The header of the next record, as far as it has arrived.
    header: [u8; 5],
    /// How many bytes of `header` have arrived.
    have: usize,
    /// Bytes of the current record's body still to come.
    left: usize,
}

impl Framing {
    /// Follows `bytes`, the next ones received, through the record headers.
    fn feed(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            if self.left > 0 {
                let n = self.left.min(bytes.len());
                self.left -= n;
                bytes = &bytes[n..];
                continue;
            }
            let n = (5 - self.have).min(bytes.len());
            self.header[self.have..self.have + n].copy_from_slice(&bytes[..n]);
            self.have += n;
            bytes = &bytes[n..];
            if self.have == 5 {
                let len = 5 + usize::from(u16::from_be_bytes([self.header[3], self.header[4]]));
                if len > MAX_RECORD {
                    return Err(coded(
                        Code::TlsProtocol,
                        format!("the peer sent a TLS record of {len} bytes, more than TLS allows"),
                        "check that the other side speaks TLS on this port.",
                    ));
                }
                self.have = 0;
                self.left = len - 5;
            }
        }
        Ok(())
    }

    /// How many more bytes end the record in progress (its header, then its
    /// body); 0 at a record boundary.
    fn to_boundary(&self) -> usize {
        if self.have > 0 {
            5 - self.have
        } else {
            self.left
        }
    }
}

/// The complete handshake messages at the start of `buf`, each as its type
/// and body. It stops at a message that has not all arrived (it starts at
/// `at`), and fails with the length of a message longer than giong-tls
/// accepts.
struct HandshakeMessages<'a> {
    buf: &'a [u8],
    /// Where the next message starts.
    at: usize,
}

impl<'a> HandshakeMessages<'a> {
    fn new(buf: &'a [u8]) -> Self {
        HandshakeMessages { buf, at: 0 }
    }
}

impl<'a> Iterator for HandshakeMessages<'a> {
    type Item = Result<(u8, &'a [u8]), usize>;

    fn next(&mut self) -> Option<Self::Item> {
        let &[typ, a, b, c, ..] = &self.buf[self.at..] else {
            return None;
        };
        let len = u32::from_be_bytes([0, a, b, c]) as usize;
        if len > MAX_HANDSHAKE_MESSAGE {
            return Some(Err(len));
        }
        let body = self.buf.get(self.at + 4..self.at + 4 + len)?;
        self.at += 4 + len;
        Some(Ok((typ, body)))
    }
}

/// For the fuzz target and the randomised tests: [`Framing`], fed `stream`
/// in pieces of the sizes `piece` picks, agrees after every piece with a
/// plain walk over the whole stream, and fails exactly when a record header
/// announces more than TLS allows.
#[cfg(any(test, fuzzing))]
pub fn check_record_framing(stream: &[u8], mut piece: impl FnMut() -> usize) {
    // The records as (start, end), end unknown for a header cut short; and
    // where the header of a record too large ends.
    let mut records = Vec::new();
    let mut too_large = None;
    let mut start = 0;
    while start < stream.len() {
        let Some(header) = stream.get(start..start + 5) else {
            records.push((start, None));
            break;
        };
        let end = start + 5 + usize::from(u16::from_be_bytes([header[3], header[4]]));
        if end - start > MAX_RECORD {
            too_large = Some(start + 5);
            records.push((start, None));
            break;
        }
        records.push((start, Some(end)));
        start = end;
    }
    let expected = |fed: usize| -> usize {
        for &(start, end) in &records {
            if fed == start {
                return 0;
            }
            if fed < start + 5 {
                return start + 5 - fed;
            }
            if let Some(end) = end {
                if fed < end {
                    return end - fed;
                }
            }
        }
        0
    };
    let mut framing = Framing::default();
    let mut fed = 0;
    while fed < stream.len() {
        let n = (1 + piece() % 300).min(stream.len() - fed);
        let result = framing.feed(&stream[fed..fed + n]);
        fed += n;
        if too_large.is_some_and(|at| fed >= at) {
            assert!(
                result.is_err(),
                "a record too large was taken, {fed} bytes in"
            );
            return;
        }
        assert!(result.is_ok(), "{result:?} {fed} bytes in");
        assert_eq!(framing.to_boundary(), expected(fed), "{fed} bytes in");
    }
}

/// For the fuzz target and the randomised tests: handshake messages that
/// arrive in records of the sizes `piece` picks, kept between records as
/// [`TlsStream`]'s receive path keeps them, come out the same as from the
/// whole stream at once, and a message too long fails at the same place.
#[cfg(any(test, fuzzing))]
pub fn check_handshake_messages(stream: &[u8], mut piece: impl FnMut() -> usize) {
    // A plain walk over the whole stream.
    let mut whole = Vec::new();
    let mut too_long = None;
    let mut at = 0;
    while let Some(&[typ, a, b, c]) = stream.get(at..at + 4) {
        let len = u32::from_be_bytes([0, a, b, c]) as usize;
        if len > MAX_HANDSHAKE_MESSAGE {
            too_long = Some((at + 4, len));
            break;
        }
        let Some(body) = stream.get(at + 4..at + 4 + len) else {
            break;
        };
        whole.push((typ, body.to_vec()));
        at += 4 + len;
    }
    // The same in pieces.
    let mut pieces = Vec::new();
    let mut kept = Vec::new();
    let mut fed = 0;
    while fed < stream.len() {
        let n = (1 + piece() % 300).min(stream.len() - fed);
        kept.extend_from_slice(&stream[fed..fed + n]);
        fed += n;
        let mut parsed = HandshakeMessages::new(&kept);
        for message in &mut parsed {
            match message {
                Ok((typ, body)) => pieces.push((typ, body.to_vec())),
                Err(len) => {
                    let (end, expected) = too_long.expect("only a message too long fails");
                    assert_eq!(len, expected);
                    assert!(fed >= end, "failed before the length arrived");
                    assert_eq!(pieces, whole[..pieces.len()], "before the failure");
                    assert_eq!(pieces.len(), whole.len());
                    return;
                }
            }
        }
        let at = parsed.at;
        kept.drain(..at);
        assert!(
            kept.len() < 4 + MAX_HANDSHAKE_MESSAGE,
            "{} bytes kept",
            kept.len()
        );
    }
    assert!(too_long.is_none(), "a message too long was taken");
    assert_eq!(pieces, whole);
    assert_eq!(
        kept,
        stream[at..],
        "what is left is the message still to come"
    );
}

// ---------------------------------------------------- the kernel's stream

/// Maps what the kernel's TLS layer returns to an error that says what
/// happened.
fn kernel_error(e: io::Error) -> io::Error {
    match e.raw_os_error() {
        Some(libc::EBADMSG) => coded(
            Code::TlsProtocol,
            "a TLS record failed to decrypt or authenticate (bad_record_mac): it was changed \
             on the way, or the peer encrypts with other keys",
            "the connection cannot go on; open a new one. If it happens on every connection, \
             check what sits between the two sides.",
        ),
        Some(libc::EMSGSIZE) => coded(
            Code::TlsProtocol,
            "the peer sent a TLS record larger than TLS allows (record_overflow)",
            "check that the other side speaks TLS on this port.",
        ),
        Some(EKEYEXPIRED) => coded(
            Code::KtlsKeyUpdate,
            "the kernel waits for new TLS keys after the peer's KeyUpdate",
            "this is a bug in giong-tls; please report it at \
             https://github.com/giong-run/Giong/issues.",
        ),
        _ => e,
    }
}

/// What a record that is not application data asks of the stream.
enum Control {
    /// Nothing more.
    Done,
    /// Send this warning alert (a refused renegotiation).
    Warn(u8),
    /// The peer asked for a `KeyUpdate` back; it is owed until sent.
    KeyUpdateOwed,
    /// The connection cannot go on; send this fatal alert first, if any.
    Fail(io::Error, Option<u8>),
}

fn peer_misbehaved(what: String) -> io::Error {
    coded(
        Code::TlsProtocol,
        what,
        "check that the other side speaks TLS correctly; the connection cannot go on.",
    )
}

impl TlsStream {
    /// `recv` once the kernel decrypts.
    ///
    /// Cancel safe: what a record changes (keys, tickets, counters, a
    /// failure) is settled before the first `.await` that follows it, and a
    /// `KeyUpdate` the peer asked for stays owed until something is sent.
    pub(crate) async fn kernel_recv(&self) -> io::Result<Vec<u8>> {
        let mut resumed = false;
        loop {
            {
                let mut plain = self.plain.borrow_mut();
                if !plain.is_empty() {
                    return Ok(mem::take(&mut *plain));
                }
            }
            if let Some(what) = self.kernel_mut().recv_failed.clone() {
                return Err(coded(
                    Code::TlsProtocol,
                    format!("this TLS connection already failed: {what}"),
                    "open a new connection; nothing more can be received on this one.",
                ));
            }
            if self.eof.get() {
                return Ok(Vec::new());
            }
            let control = match self.tcp.recv().await {
                Ok(data) if data.is_empty() => {
                    self.eof.set(true);
                    return Ok(Vec::new());
                }
                Ok(data) => match self.interleaved() {
                    Some(fail) => fail,
                    None => {
                        self.kernel_mut().key_update_requests_left = KEY_UPDATE_REQUESTS;
                        return Ok(data.to_vec());
                    }
                },
                Err(e) if e.raw_os_error() == Some(libc::EIO) => {
                    // A record that is not application data, which the
                    // kernel only hands to a receive with room for its type.
                    match recv_record(self.tcp.as_raw_fd()) {
                        Ok(record) => {
                            resumed = false;
                            self.control_record(record)
                        }
                        Err(r) if r.kind() == io::ErrorKind::WouldBlock => return Err(e),
                        Err(r) => Control::Fail(kernel_error(r), None),
                    }
                }
                Err(e) => match e.raw_os_error() {
                    // Twice in a row, the kernel did not take the keys.
                    Some(EKEYEXPIRED) if !resumed => match self.resume_receiving() {
                        Ok(()) => {
                            resumed = true;
                            continue;
                        }
                        Err(r) => Control::Fail(r, None),
                    },
                    Some(libc::EBADMSG | libc::EMSGSIZE | EKEYEXPIRED) => {
                        Control::Fail(kernel_error(e), None)
                    }
                    _ => return Err(e),
                },
            };
            match control {
                Control::Done => {}
                // A receive may be dropped at any `.await`, and a send
                // dropped half way would end the stream's sending for good,
                // so what a receive sends, it sends without waiting.
                Control::Warn(description) => self.send_alert_now(ALERT_WARNING, description),
                Control::KeyUpdateOwed => {
                    // Answer now if the socket takes it, so the peer can
                    // move on; otherwise the next send pays first (see
                    // `before_kernel_send`). If the answer fails (the peer
                    // may already have closed), the stream can no longer
                    // send, and later sends say so; what the peer sent
                    // before closing is still received.
                    let _ = self.pay_key_update_now();
                }
                Control::Fail(e, alert) => {
                    let what = e
                        .get_ref()
                        .and_then(|r| r.downcast_ref::<giong::error::Error>())
                        .map_or_else(|| e.to_string(), |g| g.message().into_owned());
                    self.kernel_mut().recv_failed = Some(what);
                    if let Some(description) = alert {
                        self.send_alert_now(ALERT_FATAL, description);
                    }
                    return Err(e);
                }
            }
        }
    }

    /// The kernel state. Never held across an `.await`.
    fn kernel_mut(&self) -> RefMut<'_, Kernel> {
        RefMut::map(self.engine.borrow_mut(), |e| match e {
            Engine::Kernel(k) => &mut **k,
            Engine::User(_) => unreachable!("not a kernel TLS stream"),
        })
    }

    /// The kernel stopped receiving for a `KeyUpdate` this side has not
    /// seen: see [`resume_receiving`]. TLS 1.2 has no key updates, and there
    /// the kernel takes no keys twice: a peer that sends a piece of a
    /// handshake message starting with 24 (it can only be asking to
    /// renegotiate, which is refused anyway) loses the connection.
    fn resume_receiving(&self) -> io::Result<()> {
        let k = self.kernel_mut();
        if k.version == Version::Tls12 {
            return Err(coded(
                Code::KtlsKeyUpdate,
                "the kernel took a piece of a handshake message from the peer for a change of \
                 keys, which TLS 1.2 does not have, and receives nothing more",
                "open a new connection. The peer asked to renegotiate, which giong-tls refuses; \
                 Ktls::Off keeps the connection in the process, where the refusal is an alert \
                 and the connection goes on.",
            ));
        }
        resume_receiving(self.tcp.as_raw_fd(), k.cipher, k.version).map_err(|e| {
            coded(
                Code::KtlsKeyUpdate,
                format!(
                    "the kernel waits for new TLS keys the peer did not change to, and did not \
                     take back the ones it has: {e}"
                ),
                "this is a bug in giong-tls; please report it at \
                 https://github.com/giong-run/Giong/issues.",
            )
        })
    }

    /// Fails the stream if part of a handshake message is waiting for the
    /// rest: "if a handshake message is split over two or more records,
    /// there MUST NOT be any other records between them" (RFC 8446, 5.1;
    /// rustls applies it to TLS 1.2 too).
    fn interleaved(&self) -> Option<Control> {
        if self.kernel_mut().handshake.is_empty() {
            return None;
        }
        Some(Control::Fail(
            peer_misbehaved(
                "the peer sent another record type in the middle of a handshake message split \
                 over records"
                    .into(),
            ),
            Some(UNEXPECTED_MESSAGE),
        ))
    }

    /// A record the kernel returned with a type other than application data.
    fn control_record(&self, (record_type, data): (u8, Vec<u8>)) -> Control {
        if record_type != HANDSHAKE {
            if let Some(fail) = self.interleaved() {
                return fail;
            }
        }
        match record_type {
            APPLICATION_DATA => {
                self.plain.borrow_mut().extend_from_slice(&data);
                Control::Done
            }
            ALERT => self.alert(&data),
            HANDSHAKE => self.handshake_record(data),
            CHANGE_CIPHER_SPEC => Control::Fail(
                peer_misbehaved("the peer sent change_cipher_spec after the handshake".into()),
                Some(UNEXPECTED_MESSAGE),
            ),
            other => Control::Fail(
                peer_misbehaved(format!(
                    "the peer sent a TLS record of unknown type {other}"
                )),
                Some(UNEXPECTED_MESSAGE),
            ),
        }
    }

    /// An alert from the peer, handled as rustls would.
    fn alert(&self, data: &[u8]) -> Control {
        let &[level, description] = data else {
            return Control::Fail(
                peer_misbehaved(format!("the peer sent an alert of {} bytes", data.len())),
                Some(DECODE_ERROR),
            );
        };
        if level != ALERT_WARNING && level != ALERT_FATAL {
            return Control::Fail(
                peer_misbehaved(format!("the peer sent an alert of level {level}")),
                Some(ILLEGAL_PARAMETER),
            );
        }
        if description == CLOSE_NOTIFY {
            self.close_notify.set(true);
            self.eof.set(true);
            return Control::Done;
        }
        let alert = tls_error(rustls::Error::AlertReceived(description.into()));
        if level == ALERT_FATAL {
            return Control::Fail(alert, None);
        }
        let mut k = self.kernel_mut();
        if k.warnings_left == 0 {
            return Control::Fail(
                peer_misbehaved("the peer sent too many warning alerts".into()),
                None,
            );
        }
        k.warnings_left -= 1;
        // TLS 1.3 has no warnings, except, for no good reason, user_canceled.
        if k.version == Version::Tls13 && description != USER_CANCELED {
            return Control::Fail(alert, Some(DECODE_ERROR));
        }
        Control::Done
    }

    /// Handshake messages after the handshake: session tickets, key updates
    /// and, in TLS 1.2, requests to renegotiate (refused, as rustls does).
    fn handshake_record(&self, data: Vec<u8>) -> Control {
        if data.is_empty() {
            return Control::Fail(
                peer_misbehaved("the peer sent an empty handshake record".into()),
                Some(UNEXPECTED_MESSAGE),
            );
        }
        let mut messages = {
            let mut k = self.kernel_mut();
            k.handshake.extend_from_slice(&data);
            mem::take(&mut k.handshake)
        };
        let mut result = Control::Done;
        let mut parsed = HandshakeMessages::new(&messages);
        while let Some(message) = parsed.next() {
            let (typ, body) = match message {
                Ok(message) => message,
                Err(len) => {
                    return Control::Fail(
                        peer_misbehaved(format!(
                            "the peer sent a handshake message of {len} bytes"
                        )),
                        Some(DECODE_ERROR),
                    )
                }
            };
            let last_in_record = parsed.at == messages.len();
            match self.post_handshake(typ, body, last_in_record) {
                Control::Done => {}
                fail @ Control::Fail(..) => return fail,
                other => result = other,
            }
        }
        let at = parsed.at;
        messages.drain(..at);
        if messages.len() > MAX_HANDSHAKE_MESSAGE + 4 {
            return Control::Fail(
                peer_misbehaved("the peer sent a handshake message that never ends".into()),
                Some(DECODE_ERROR),
            );
        }
        self.kernel_mut().handshake = messages;
        result
    }

    fn post_handshake(&self, typ: u8, body: &[u8], last_in_record: bool) -> Control {
        let mut k = self.kernel_mut();
        let client = matches!(k.side, Side::Client(_));
        match (k.version, typ) {
            (Version::Tls13, NEW_SESSION_TICKET) if client => {
                if let Side::Client(c) = &mut k.side {
                    if let Err(e) = c.handle_new_session_ticket(body) {
                        return Control::Fail(tls_error(e), Some(DECODE_ERROR));
                    }
                }
                Control::Done
            }
            (Version::Tls13, KEY_UPDATE) => {
                // The keys change after this message, so it has to end its
                // record (RFC 8446, section 5.1).
                if !last_in_record {
                    return Control::Fail(
                        peer_misbehaved("the peer's KeyUpdate does not end its record".into()),
                        Some(UNEXPECTED_MESSAGE),
                    );
                }
                let requested = match body {
                    [0] => false,
                    [1] => true,
                    [other] => {
                        return Control::Fail(
                            peer_misbehaved(format!(
                                "the peer sent a KeyUpdate with request_update {other}"
                            )),
                            Some(ILLEGAL_PARAMETER),
                        )
                    }
                    _ => {
                        return Control::Fail(
                            peer_misbehaved("the peer sent a malformed KeyUpdate".into()),
                            Some(DECODE_ERROR),
                        )
                    }
                };
                drop(k);
                self.peer_key_update(requested)
            }
            (Version::Tls12, HELLO_REQUEST) if client => Self::refuse_renegotiation(&mut k),
            (Version::Tls12, CLIENT_HELLO) if !client => Self::refuse_renegotiation(&mut k),
            _ => Control::Fail(
                peer_misbehaved(format!(
                    "the peer sent handshake message {typ} after the handshake"
                )),
                Some(UNEXPECTED_MESSAGE),
            ),
        }
    }

    /// Refuses a TLS 1.2 renegotiation with a warning, once, as rustls does.
    fn refuse_renegotiation(k: &mut Kernel) -> Control {
        if k.renegotiations_left == 0 {
            return Control::Fail(
                peer_misbehaved("the peer asked to renegotiate again after being refused".into()),
                None,
            );
        }
        k.renegotiations_left -= 1;
        Control::Warn(NO_RENEGOTIATION)
    }

    /// The peer's TLS 1.3 `KeyUpdate`: from the next record on it encrypts
    /// with new keys. If it asks for one back, ours is owed, and goes out
    /// before anything else this side sends.
    fn peer_key_update(&self, requested: bool) -> Control {
        let fd = self.tcp.as_raw_fd();
        let mut k = self.kernel_mut();
        if k.key_update_requests_left == 0 {
            return Control::Fail(
                peer_misbehaved("the peer sent too many KeyUpdate messages".into()),
                Some(UNEXPECTED_MESSAGE),
            );
        }
        k.key_update_requests_left -= 1;
        if !k.can_update_keys {
            return Control::Fail(
                coded(
                    Code::KtlsKeyUpdate,
                    "the peer changed its TLS 1.3 keys (KeyUpdate), and this kernel cannot take \
                     new keys on a live connection",
                    "run Linux 6.14 or newer, or use Ktls::Auto, which keeps TLS 1.3 in the \
                     process on older kernels.",
                ),
                None,
            );
        }
        let version = k.version;
        let installed =
            k.side
                .update_secret(false)
                .map_err(tls_error)
                .and_then(|(seq, secrets)| {
                    CryptoInfo::new(version, &secrets, seq, false)?
                        .install(fd, false)
                        .map_err(|e| ktls_setup(format!("new TLS_RX key: {e}")))
                });
        if let Err(e) = installed {
            return Control::Fail(e, None);
        }
        KEY_UPDATES.fetch_add(1, Ordering::Relaxed);
        if requested {
            k.key_update_owed = true;
            Control::KeyUpdateOwed
        } else {
            Control::Done
        }
    }

    /// Sends a `KeyUpdate` (not asking for one back) and switches the
    /// kernel to the next sending key. The caller holds the send lock. On
    /// failure the stream cannot send any more: the peer may already expect
    /// the new key.
    async fn update_sending_keys(&self) -> io::Result<()> {
        // KeyUpdate, 1 byte of body: update_not_requested.
        let message = vec![KEY_UPDATE, 0, 0, 1, 0];
        let (res, _, _) = self
            .tcp
            .send_with_control(message, record_type_cmsg(HANDSHAKE))
            .await;
        match res {
            Ok(5) => {}
            Ok(n) => {
                self.broken.set(true);
                return Err(unexpected(&format!(
                    "the kernel sent {n} of the 5 bytes of a KeyUpdate"
                )));
            }
            Err(e) => {
                self.broken.set(true);
                return Err(kernel_error(e));
            }
        }
        self.next_sending_key()
    }

    /// The `KeyUpdate` the peer asked for, sent without waiting, for a
    /// receive: if no task is writing and the socket takes the record now.
    /// Otherwise it stays owed, and the next send pays it before its data.
    fn pay_key_update_now(&self) -> io::Result<()> {
        let owed = self.kernel_mut().key_update_owed;
        if !owed || self.sending.get() || self.cannot_send().is_some() {
            return Ok(());
        }
        match send_record_now(self.tcp.as_raw_fd(), HANDSHAKE, &[KEY_UPDATE, 0, 0, 1, 0]) {
            Ok(true) => self.next_sending_key(),
            Ok(false) => Ok(()),
            Err(e) => {
                self.broken.set(true);
                Err(kernel_error(e))
            }
        }
    }

    /// Switches the kernel to the next sending key, after a `KeyUpdate`
    /// went out. On failure the stream cannot send any more.
    fn next_sending_key(&self) -> io::Result<()> {
        let fd = self.tcp.as_raw_fd();
        let mut k = self.kernel_mut();
        let version = k.version;
        let installed = k
            .side
            .update_secret(true)
            .map_err(tls_error)
            .and_then(|(seq, secrets)| {
                CryptoInfo::new(version, &secrets, seq, true)?
                    .install(fd, true)
                    .map_err(|e| ktls_setup(format!("new TLS_TX key: {e}")))?;
                Ok(seq)
            });
        match installed {
            Ok(seq) => {
                k.sent_base = seq;
                k.sent_since = 0;
                k.key_update_owed = false;
                drop(k);
                KEY_UPDATES.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(e) => {
                drop(k);
                self.broken.set(true);
                Err(e)
            }
        }
    }

    /// Sends one alert through the kernel without waiting, for a receive.
    /// Best effort: the connection is usually ending, and an alert the
    /// socket has no room for, or that would land inside another task's
    /// write, is not sent.
    fn send_alert_now(&self, level: u8, description: u8) {
        if self.cannot_send().is_some() {
            return;
        }
        let sent = if self.sending.get() {
            Ok(false)
        } else {
            send_record_now(self.tcp.as_raw_fd(), ALERT, &[level, description])
        };
        if sent.is_err() || level == ALERT_FATAL {
            self.closed.set(Some(Code::TlsBroken));
        }
    }

    /// `write_all` once the kernel encrypts.
    #[allow(clippy::manual_async_fn)]
    pub(crate) fn kernel_write_all<B: giong::IoBuf>(
        &self,
        buf: B,
    ) -> impl Future<Output = (io::Result<()>, B)> + '_ {
        async move {
            let sending = self.lock_send().await;
            if let Err(e) = self.before_kernel_send(buf.len()).await {
                // Nothing of `buf` was sent; a failed key update has already
                // marked the stream broken.
                sending.done();
                return (Err(e), buf);
            }
            let (res, buf) = self.tcp.write_all(buf).await;
            match res {
                Ok(()) => {
                    sending.done();
                    (Ok(()), buf)
                }
                // Part of `buf` may be gone: the stream is cut, as in process.
                Err(e) => (Err(kernel_error(e)), buf),
            }
        }
    }

    /// `write_all_vectored` once the kernel encrypts.
    #[allow(clippy::manual_async_fn)]
    pub(crate) fn kernel_write_all_vectored<B: giong::IoBuf>(
        &self,
        bufs: Vec<B>,
    ) -> impl Future<Output = (io::Result<()>, Vec<B>)> + '_ {
        async move {
            let len = bufs.iter().map(giong::IoBuf::len).sum();
            let sending = self.lock_send().await;
            if let Err(e) = self.before_kernel_send(len).await {
                sending.done();
                return (Err(e), bufs);
            }
            let (res, bufs) = self.tcp.write_all_vectored(bufs).await;
            match res {
                Ok(()) => {
                    sending.done();
                    (Ok(()), bufs)
                }
                Err(e) => (Err(kernel_error(e)), bufs),
            }
        }
    }

    /// `send_file` once the kernel encrypts: `sendfile(2)` straight from
    /// the page cache, the kernel encrypting as it sends.
    pub(crate) async fn kernel_send_file(
        &self,
        file: &giong::fs::File,
        offset: u64,
        len: u64,
    ) -> io::Result<()> {
        let sending = self.lock_send().await;
        let records = usize::try_from(len).unwrap_or(usize::MAX);
        if let Err(e) = self.before_kernel_send(records).await {
            sending.done();
            return Err(e);
        }
        match self.tcp.send_file(file, offset, len).await {
            Ok(()) => {
                sending.done();
                Ok(())
            }
            // The file was short: what it had went out as whole records (a
            // record left open is closed by the next write, or by
            // `close_notify`), so the stream can still send.
            Err(e) if giong::error::code(&e) == Some(Code::FileTooShort) => {
                sending.done();
                Err(e)
            }
            Err(e) => Err(kernel_error(e)),
        }
    }

    /// Refuses to send on a closed or broken stream, sends a `KeyUpdate` the
    /// peer asked for, and keeps the number of records under one key below
    /// the cipher's limit: a key update where the kernel can take new keys,
    /// `close_notify` and an error elsewhere (as rustls does for TLS 1.2).
    /// The caller holds the send lock.
    ///
    /// The sends it may make are rare (the peer asks for a key update, or a
    /// key has encrypted millions of records) and boxed: inline, each would
    /// make every write's future as large as itself, and a write's future is
    /// kept beside the idle state of whatever waits for it.
    async fn before_kernel_send(&self, len: usize) -> io::Result<()> {
        if let Some(e) = self.cannot_send() {
            return Err(e);
        }
        if self.kernel_mut().key_update_owed {
            Box::pin(self.update_sending_keys()).await?;
        }
        let add = records_for(len);
        let fd = self.tcp.as_raw_fd();
        let near_limit = {
            let mut k = self.kernel_mut();
            if k.sent_base + k.sent_since + add < k.record_limit {
                k.sent_since += add;
                false
            } else {
                // Close to the limit by the estimate: ask the kernel.
                k.sent_base = sent_records(fd, k.cipher, k.version).map_err(kernel_error)?;
                k.sent_since = 0;
                if k.sent_base + add < k.record_limit {
                    k.sent_since = add;
                    false
                } else {
                    true
                }
            }
        };
        if !near_limit {
            return Ok(());
        }
        Box::pin(self.at_record_limit(add)).await
    }

    /// The rest of [`before_kernel_send`](Self::before_kernel_send) when the
    /// next `add` records would reach the cipher's limit under one key.
    async fn at_record_limit(&self, add: u64) -> io::Result<()> {
        if self.kernel_mut().can_update_keys {
            self.update_sending_keys().await?;
            self.kernel_mut().sent_since = add;
            return Ok(());
        }
        // No new keys to be had: end the stream cleanly, as rustls does.
        let (res, _, _) = self
            .tcp
            .send_with_control(vec![ALERT_WARNING, CLOSE_NOTIFY], record_type_cmsg(ALERT))
            .await;
        // The connection ends either way; the error below says why.
        drop(res);
        self.closed.set(Some(Code::TlsKeysExhausted));
        Err(crate::sending_closed(Code::TlsKeysExhausted))
    }

    /// `shutdown` once the kernel encrypts: `close_notify`, then FIN.
    pub(crate) async fn kernel_shutdown(&self) -> io::Result<()> {
        let sending = self.lock_send().await;
        if self.cannot_send().is_none() {
            let (res, _, _) = self
                .tcp
                .send_with_control(vec![ALERT_WARNING, CLOSE_NOTIFY], record_type_cmsg(ALERT))
                .await;
            self.closed.set(Some(Code::TlsBroken));
            if let Err(e) = res {
                // Close the TCP side anyway, so the peer is not left waiting.
                sending.done();
                let _ = self.tcp.shutdown(std::net::Shutdown::Write);
                return if self.peer_gone(&e) {
                    Ok(())
                } else {
                    Err(kernel_error(e))
                };
            }
        }
        sending.done();
        crate::write_side_closed(self.tcp.shutdown(std::net::Shutdown::Write))
    }
}

/// The most records one key may encrypt (RFC 8446, section 5.5; the same
/// bound is applied to TLS 1.2 AES-GCM).
fn confidentiality_limit(suite: &SupportedCipherSuite) -> u64 {
    match suite {
        SupportedCipherSuite::Tls12(s) => s.common.confidentiality_limit,
        SupportedCipherSuite::Tls13(s) => s.common.confidentiality_limit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn kernel_releases_are_read_and_6_0_is_refused() {
        assert_eq!(major_minor("6.0.19-060019-generic"), Some((6, 0)));
        assert_eq!(major_minor("6.1.155-0601155-generic"), Some((6, 1)));
        assert_eq!(major_minor("7.0.0-43-generic"), Some((7, 0)));
        assert_eq!(major_minor("5.15"), Some((5, 15)));
        assert_eq!(major_minor("6"), None);
        assert_eq!(major_minor("linux"), None);
        let release = kernel_release().unwrap();
        assert_eq!(
            kernel_known_bad().is_some(),
            major_minor(&release) == Some((6, 0)),
            "{release}"
        );
    }

    #[test]
    fn the_kernel_never_reuses_a_tls12_gcm_nonce_rustls_used() {
        let ivs = [
            0u64,
            1,
            0x0123_4567_89ab_cdef,
            u64::MAX,
            u64::MAX - 1,
            0x8000_0000_0000_0000,
            0x7fff_ffff_ffff_ffff,
            0xffff_ffff_0000_0000,
        ];
        let used_counts = (1..300u64).chain([1 << 20, (1 << 24) - 1, 1 << 24, u64::MAX >> 1]);
        for iv in ivs {
            for used in used_counts.clone() {
                let start = u64::from_be_bytes(tls12_gcm_explicit_iv(iv.to_be_bytes(), used));
                // rustls used `iv ^ 0 .. iv ^ (used - 1)`, which all lie in
                // the aligned block of `block` values holding `iv`. The
                // kernel counts up from `start`: it reaches that block again
                // only after 2^64 - block records, so never under the 2^24
                // limit. Checked for every nonce rustls used, when there are
                // few enough to list.
                let block = used.next_power_of_two().max(1);
                let base = iv & !(block - 1);
                assert_eq!(start, base.wrapping_add(block), "iv {iv:#x} used {used}");
                if used <= 300 {
                    for seq in 0..used {
                        let distance = (iv ^ seq).wrapping_sub(start);
                        assert!(distance >= 0u64.wrapping_sub(block), "iv {iv:#x} seq {seq}");
                        assert!(distance > 1 << 24);
                    }
                }
            }
        }
        assert_eq!(tls12_gcm_explicit_iv([9; 8], 0), [9; 8]);
        // The common case: only Finished was sent (sequence number 0).
        assert_eq!(
            u64::from_be_bytes(tls12_gcm_explicit_iv(41u64.to_be_bytes(), 1)),
            42
        );
    }

    #[test]
    fn crypto_info_has_the_kernel_layout() {
        let key = |n: u8| -> Vec<u8> { (0..n).collect() };
        let iv: [u8; 12] = [
            0x10, 0x11, 0x12, 0x13, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27,
        ];
        let make = |cipher: u8| -> ConnectionTrafficSecrets {
            let k = rustls::crypto::cipher::AeadKey::from(<[u8; 32]>::try_from(key(32)).unwrap());
            let iv = rustls::crypto::cipher::Iv::from(iv);
            match cipher {
                0 => ConnectionTrafficSecrets::Aes256Gcm { key: k, iv },
                _ => ConnectionTrafficSecrets::Chacha20Poly1305 { key: k, iv },
            }
        };
        let mut info = CryptoInfo::new(Version::Tls13, &make(0), 7, true).unwrap();
        let b = info.bytes_mut().to_vec();
        assert_eq!(b.len(), 56);
        assert_eq!(&b[0..2], &TLS_1_3_VERSION.to_ne_bytes());
        assert_eq!(&b[2..4], &TLS_CIPHER_AES_GCM_256.to_ne_bytes());
        assert_eq!(&b[4..12], &iv[4..12], "iv: the last 8 bytes");
        assert_eq!(&b[12..44], &key(32)[..], "key");
        assert_eq!(&b[44..48], &iv[..4], "salt: the first 4 bytes");
        assert_eq!(&b[48..56], &7u64.to_be_bytes(), "rec_seq, big-endian");

        let mut info = CryptoInfo::new(Version::Tls12, &make(1), 1, true).unwrap();
        let b = info.bytes_mut().to_vec();
        assert_eq!(&b[2..4], &TLS_CIPHER_CHACHA20_POLY1305.to_ne_bytes());
        assert_eq!(&b[4..16], &iv, "ChaCha takes the whole nonce, untouched");
        assert_eq!(&b[16..48], &key(32)[..]);
        assert_eq!(&b[48..56], &1u64.to_be_bytes());

        // TLS 1.2 AES-GCM: the sending direction moves the explicit nonce
        // past what rustls used; the receiving one leaves it alone.
        let gcm = || ConnectionTrafficSecrets::Aes256Gcm {
            key: rustls::crypto::cipher::AeadKey::from(<[u8; 32]>::try_from(key(32)).unwrap()),
            iv: rustls::crypto::cipher::Iv::from(iv),
        };
        let mut tx = CryptoInfo::new(Version::Tls12, &gcm(), 1, true).unwrap();
        let mut rx = CryptoInfo::new(Version::Tls12, &gcm(), 1, false).unwrap();
        let (tx, rx) = (tx.bytes_mut().to_vec(), rx.bytes_mut().to_vec());
        assert_eq!(&rx[4..12], &iv[4..12]);
        let explicit = u64::from_be_bytes(iv[4..12].try_into().unwrap());
        assert_eq!(&tx[4..12], &(explicit + 1).to_be_bytes());
    }

    #[test]
    fn records_are_read_up_to_a_boundary() {
        let record = |len: u16| -> Vec<u8> {
            let mut r = vec![23, 3, 3];
            r.extend_from_slice(&len.to_be_bytes());
            r.extend(std::iter::repeat(0).take(len as usize));
            r
        };
        let mut framing = Framing::default();
        assert_eq!(framing.to_boundary(), 0);
        framing.feed(&[23, 3]).unwrap();
        assert_eq!(framing.to_boundary(), 3, "the rest of the header");
        framing.feed(&record(10)[2..]).unwrap();
        assert_eq!(framing.to_boundary(), 0, "whole");
        framing.feed(&record(100)[..20]).unwrap();
        assert_eq!(framing.to_boundary(), 85, "the rest of the second");
        // Byte by byte, as reads may split them.
        for b in &record(100)[20..] {
            framing.feed(&[*b]).unwrap();
        }
        assert_eq!(framing.to_boundary(), 0);
        framing.feed(&record(0)).unwrap();
        assert_eq!(framing.to_boundary(), 0, "an empty record");
        let mut huge = vec![23, 3, 3];
        huge.extend_from_slice(&u16::MAX.to_be_bytes());
        assert!(Framing::default().feed(&huge).is_err());
    }

    /// What the fuzz target `ktls_records` checks, on streams built from
    /// records and handshake messages of random sizes, cut at random places
    /// and sometimes damaged. xorshift, so a failure can be replayed.
    #[test]
    fn records_and_handshake_messages_agree_however_they_are_split() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as usize
        };
        for round in 0..3000 {
            let mut stream = Vec::new();
            for _ in 0..1 + next() % 6 {
                // Lengths around the limits, and small ones.
                let len = match next() % 4 {
                    0 => next() % 40,
                    1 => MAX_RECORD - 5 - 2 + next() % 4,
                    2 => MAX_HANDSHAKE_MESSAGE - 1 + next() % 3,
                    _ => next() % 2000,
                };
                if round % 2 == 0 {
                    stream.extend_from_slice(&[23, 3, 3]);
                    stream.extend_from_slice(&(len.min(0xffff) as u16).to_be_bytes());
                } else {
                    stream.push(NEW_SESSION_TICKET);
                    stream.extend_from_slice(&(len as u32).to_be_bytes()[1..]);
                }
                stream.extend((0..len.min(5000)).map(|_| next() as u8));
            }
            if next() % 3 == 0 {
                let at = next() % stream.len();
                stream[at] = next() as u8;
            }
            if next() % 3 == 0 {
                stream.truncate(next() % stream.len());
            }
            check_record_framing(&stream, &mut next);
            check_handshake_messages(&stream, &mut next);
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_record_type_control_message_is_well_formed() {
        let c = record_type_cmsg(ALERT);
        // SAFETY: test only; `c` holds one control message.
        let space = unsafe { libc::CMSG_SPACE(1) } as usize;
        assert_eq!(c.len(), space);
        let mut aligned = vec![0u64; space.div_ceil(8)];
        // SAFETY: both buffers hold `space` bytes.
        unsafe { std::ptr::copy_nonoverlapping(c.as_ptr(), aligned.as_mut_ptr().cast(), space) };
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_control = aligned.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        // SAFETY: walks the one message in `aligned`.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            assert_eq!((*cmsg).cmsg_level, SOL_TLS);
            assert_eq!((*cmsg).cmsg_type, TLS_SET_RECORD_TYPE);
            assert_eq!(*libc::CMSG_DATA(cmsg), ALERT);
        }
    }

    /// `true` if the kernel does kTLS; otherwise the test says why and
    /// passes, or fails if `GIONG_KTLS_REQUIRED` is set.
    fn kernel_tls() -> bool {
        let support = ktls_support();
        if support.is_available() {
            return true;
        }
        assert!(
            std::env::var_os("GIONG_KTLS_REQUIRED").is_none(),
            "GIONG_KTLS_REQUIRED is set, but {support}"
        );
        eprintln!("skipped: {support}");
        false
    }

    /// An acceptor whose connections go to the kernel and a connector that
    /// stays in the process, both allowing `suite` only.
    fn kernel_server(suite: SupportedCipherSuite) -> (crate::TlsAcceptor, crate::TlsConnector) {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let mut provider = crate::ring_provider();
        provider.cipher_suites = vec![suite];
        let provider = Arc::new(provider);
        let der = rustls::pki_types::PrivatePkcs8KeyDer::from(key.key_pair.serialize_der());
        let server = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[suite.version()])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![key.cert.der().clone()], der.into())
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(key.cert.der().clone()).unwrap();
        let client = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[suite.version()])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (
            crate::TlsAcceptor::with_config(Arc::new(server))
                .ktls(Ktls::Required)
                .unwrap(),
            crate::TlsConnector::with_config(Arc::new(client)),
        )
    }

    #[test]
    fn the_sending_key_changes_or_the_stream_ends_before_the_cipher_limit() {
        if !kernel_tls() {
            return;
        }
        use rustls::crypto::ring::cipher_suite as suites;
        for suite in [
            suites::TLS13_AES_128_GCM_SHA256,
            suites::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
        ] {
            let rekeys = suite.tls13().is_some() && ktls_support().key_update();
            let (acceptor, connector) = kernel_server(suite);
            giong::block_on(async move {
                let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let accept = giong::spawn(async move {
                    let tcp = listener.accept().await.unwrap();
                    acceptor.accept(tcp).await.unwrap()
                });
                let tcp = TcpStream::connect(addr).await.unwrap();
                let client = connector.connect("localhost", tcp).await.unwrap();
                let server = accept.await.unwrap();
                assert!(server.is_ktls() && !client.is_ktls());
                // Pretend the cipher allows 30 more records under one key.
                {
                    let mut k = server.kernel_mut();
                    k.record_limit = k.sent_base + 30;
                }
                let updates = ktls_stats().key_updates;
                let reader = giong::spawn(async move {
                    let mut got = Vec::new();
                    loop {
                        let data = client.recv().await.unwrap();
                        if data.is_empty() {
                            break (got, client.received_close_notify());
                        }
                        got.extend_from_slice(&data);
                    }
                });
                let mut sent = 0u8;
                let mut ended = None;
                for i in 0..100u8 {
                    match server.write_all(vec![i; 1000]).await.0 {
                        Ok(()) => sent += 1,
                        Err(e) => {
                            ended = Some(e);
                            break;
                        }
                    }
                }
                if rekeys {
                    // TLS 1.3 on Linux 6.14+: new keys, and the data goes on.
                    assert!(ended.is_none(), "{ended:?}");
                    server.shutdown().await.unwrap();
                } else {
                    // Otherwise close_notify, then an error that says why.
                    let e = ended.expect("sending stops at the limit");
                    assert_eq!(giong::error::code(&e), Some(Code::TlsKeysExhausted), "{e}");
                    assert!((10..30).contains(&sent), "{sent} writes");
                    let again = server.write_all(vec![0]).await.0.unwrap_err();
                    assert_eq!(giong::error::code(&again), Some(Code::TlsKeysExhausted));
                }
                let (got, close_notify) = reader.await.unwrap();
                assert!(close_notify);
                let expected: Vec<u8> = (0..sent).flat_map(|i| vec![i; 1000]).collect();
                assert!(got == expected, "{} of {} bytes", got.len(), expected.len());
                if rekeys {
                    assert!(ktls_stats().key_updates >= updates + 2);
                }
            });
        }
    }

    #[test]
    fn checking_for_recv_neither_waits_nor_takes_data() {
        giong::block_on(async {
            let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let client = TcpStream::connect(addr).await.unwrap();
            let server = listener.accept().await.unwrap();
            // Nothing to read: the check must not wait for the peer.
            let check = timeout(Duration::from_secs(5), recv_was_used(&client)).await;
            assert!(!check.expect("returned at once").unwrap());
            // Data waiting: the check leaves it in the socket.
            let (res, _) = server.write_all(b"kept".to_vec()).await;
            res.unwrap();
            giong::time::sleep(Duration::from_millis(20)).await;
            assert!(!recv_was_used(&client).await.unwrap());
            let (res, buf) = client.read(Vec::with_capacity(16)).await;
            assert_eq!(res.unwrap(), 4);
            assert_eq!(buf, b"kept");
            // After recv: declined.
            let (res, _) = server.write_all(b"more".to_vec()).await;
            res.unwrap();
            assert_eq!(&client.recv().await.unwrap()[..], b"more");
            assert!(recv_was_used(&client).await.unwrap());
            drop((client, server, listener));
            giong::time::sleep(Duration::from_millis(50)).await;
            let stats = giong::observe::worker_stats();
            assert_eq!(stats.tracked_ops, 0, "{stats:?}");
        });
    }

    #[test]
    fn the_probe_explains_itself() {
        let support = ktls_support();
        let line = support.to_string();
        assert!(line.starts_with("kTLS "), "{line}");
        if let Some(why) = support.unavailable_reason() {
            assert!(!support.is_available());
            assert!(line.contains(why));
        }
    }
}
