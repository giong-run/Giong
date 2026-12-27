//! rustls in the process, through its unbuffered API, so that giong-tls owns
//! every buffer a connection uses.
//!
//! rustls' buffered `Connection` keeps a 4 KiB receive buffer for the life
//! of the connection, idle or not; it is most of what an idle HTTPS
//! connection costs. Here received bytes are processed from a per-thread
//! scratch buffer, and a connection keeps a buffer of its own only while it
//! holds part of a record: an idle connection holds none.
//!
//! [`User`] offers what the stream needs of a buffered connection: records
//! to send ([`wants_write`](User::wants_write), [`write_tls`](User::write_tls)),
//! received bytes in and plaintext out ([`read_tls`](User::read_tls)),
//! plaintext in and records out ([`encrypt`](User::encrypt)), and
//! `close_notify`.

use std::cell::RefCell;
use std::mem;

use rustls::client::UnbufferedClientConnection;
use rustls::pki_types::CertificateDer;
use rustls::server::UnbufferedServerConnection;
use rustls::unbuffered::{ConnectionState, EncodeError, EncryptError, UnbufferedStatus};
use rustls::{AlertDescription, HandshakeKind, ProtocolVersion};

use crate::records::{self, Records};
use crate::vault;

/// The most a connection holds of records rustls has not used up yet: a
/// handshake message of up to 64 KiB spread over records (what rustls'
/// buffered connection allows), and the records around it.
pub(crate) const MAX_PARTIAL: usize = (64 << 10) + 2 * MAX_RECORD;

/// The largest TLS record on the wire: a header, 16 KiB of plaintext and
/// what encryption adds (RFC 8446 section 5.2 allows 256 bytes, TLS 1.2
/// 2048).
const MAX_RECORD: usize = 5 + (16 << 10) + 2048;

/// Room made in the output buffer for each record of plaintext encrypted:
/// a header, a tag, the TLS 1.3 content type or the TLS 1.2 explicit nonce.
/// rustls says how much it needs if this is too little.
const RECORD_OVERHEAD: usize = 64;

/// The largest scratch buffer a thread keeps between receives.
const SCRATCH_KEPT: usize = 64 << 10;

thread_local! {
    /// Received bytes being processed: rustls decrypts records in place, so
    /// they need a buffer it may write to. Shared by the thread's
    /// connections, since processing never waits.
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Why [`User::encrypt`] refused data.
pub(crate) enum Refused {
    /// The key may encrypt no more records and cannot be changed;
    /// `close_notify` is queued when rustls sends one.
    Exhausted,
    /// The connection cannot send application data (handshake not over, or
    /// `close_notify` sent).
    Closed,
    Tls(rustls::Error),
}

enum Side {
    /// rustls, until the handshake is over (and after it, for a connection
    /// [`Records`] does not take). Boxed, so that the stream is not the
    /// size of rustls' connection once records take over.
    Server(Box<Server>),
    Client(Box<UnbufferedClientConnection>),
    /// After the handshake: see [`records`].
    Records(Box<Records>),
    /// Only while rustls' connection moves into [`Records`].
    Moving,
}

/// What [`User::process`] stopped at.
enum Stop {
    /// Every complete record has been processed; more input is needed to go
    /// on, and application data may be sent if the handshake allows it.
    Idle,
    /// Application data arrived before the handshake ended (0-RTT).
    EarlyData,
}

pub(crate) struct User {
    side: Side,
    /// The connection moves to [`Records`] once its handshake is over, if
    /// [`records::takes`] it: rustls' configuration allows secret
    /// extraction and `GIONG_TLS_RECORDS` does not say `rustls`.
    records: bool,
    /// [`Records`] keeps its keys in the key vault (see [`crate::KeyVault`]),
    /// where the thread has one.
    vault: bool,
    /// [`Records`]: `close_notify` has been queued.
    closed: bool,
    /// Records rustls has emitted that wait to be sent: handshake messages,
    /// session tickets, key updates, alerts. No capacity when empty.
    queued: Vec<u8>,
    /// Received bytes rustls has not used up: part of a record, or records
    /// of a handshake message whose rest has not arrived. No capacity when
    /// empty.
    partial: Vec<u8>,
    /// rustls has handed over the peer's `close_notify`.
    peer_closed: bool,
    /// The error that ended the connection: every later call returns it.
    failed: Option<rustls::Error>,
}

/// A server's rustls connection, and the application traffic secrets
/// caught during its handshake for [`Records`] (see [`records::capture`]).
struct Server {
    conn: UnbufferedServerConnection,
    traffic: Option<records::capture::Traffic>,
}

impl std::ops::Deref for Server {
    type Target = UnbufferedServerConnection;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

impl std::ops::DerefMut for Server {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.conn
    }
}

impl User {
    /// `records`: the connection may move to [`Records`] after its
    /// handshake (see [`records::allowed`]). `vault`: its keys then go into
    /// the key vault.
    pub(crate) fn server(
        conn: UnbufferedServerConnection,
        records: bool,
        vault: bool,
    ) -> Result<Self, rustls::Error> {
        Self::new(
            Side::Server(Box::new(Server {
                conn,
                traffic: None,
            })),
            records,
            vault,
        )
    }

    pub(crate) fn client(
        conn: UnbufferedClientConnection,
        records: bool,
        vault: bool,
    ) -> Result<Self, rustls::Error> {
        Self::new(Side::Client(Box::new(conn)), records, vault)
    }

    fn new(side: Side, records: bool, vault: bool) -> Result<Self, rustls::Error> {
        let mut user = Self {
            side,
            records,
            vault,
            closed: false,
            queued: Vec::new(),
            partial: Vec::new(),
            peer_closed: false,
            failed: None,
        };
        // A client's first flight (its ClientHello) is ready at once.
        user.process_partial(&mut Vec::new())?;
        Ok(user)
    }

    /// rustls' state, while rustls has the connection.
    fn common_state(&self) -> Option<&rustls::CommonState> {
        match &self.side {
            Side::Server(c) => Some(c),
            Side::Client(c) => Some(c),
            Side::Records(_) | Side::Moving => None,
        }
    }

    pub(crate) fn is_server(&self) -> bool {
        match &self.side {
            Side::Server(_) => true,
            Side::Records(r) => r.is_server(),
            Side::Client(_) | Side::Moving => false,
        }
    }

    pub(crate) fn is_handshaking(&self) -> bool {
        self.common_state().is_some_and(|c| c.is_handshaking())
    }

    pub(crate) fn protocol_version(&self) -> Option<ProtocolVersion> {
        match self.common_state() {
            Some(c) => c.protocol_version(),
            None => Some(ProtocolVersion::TLSv1_3),
        }
    }

    pub(crate) fn alpn_protocol(&self) -> Option<&[u8]> {
        match &self.side {
            Side::Records(r) => r.alpn_protocol(),
            _ => self.common_state()?.alpn_protocol(),
        }
    }

    pub(crate) fn peer_certificates(&self) -> Option<&[CertificateDer<'static>]> {
        match &self.side {
            Side::Records(r) => r.peer_certificates(),
            _ => self.common_state()?.peer_certificates(),
        }
    }

    pub(crate) fn handshake_kind(&self) -> Option<HandshakeKind> {
        match &self.side {
            Side::Records(r) => Some(r.handshake_kind()),
            _ => self.common_state()?.handshake_kind(),
        }
    }

    /// The group the handshake agreed its keys with, while rustls has the
    /// connection: asked once, when the handshake ends.
    fn key_exchange(&self) -> Option<rustls::NamedGroup> {
        let group = self.common_state()?.negotiated_key_exchange_group()?;
        Some(group.name())
    }

    /// Under [`KeyVault::Required`](crate::KeyVault::Required), after the
    /// handshake: why this connection's keys are not, and will not be, in
    /// the key vault behind a protection key, if they are not. A
    /// connection still with rustls whose records take it at its next read
    /// or write counts as in the vault: [`take_records`](Self::take_records)
    /// puts its keys there or fails the stream.
    pub(crate) fn vault_refusal(&self) -> Option<&'static str> {
        if self.failed.is_some() {
            return Some(
                "the connection failed as its keys moved into the vault (no vault memory?)",
            );
        }
        if let Side::Records(r) = &self.side {
            return if r.in_vault() && vault::protected() {
                None
            } else {
                Some("this thread has no protection key for the vault")
            };
        }
        let common = self.common_state()?;
        let version = common.protocol_version();
        if version != Some(ProtocolVersion::TLSv1_3) {
            return Some("the connection uses TLS 1.2, whose keys rustls keeps");
        }
        if !records::takes(version, common.negotiated_cipher_suite()) {
            return Some("the cipher suite stays with rustls (FIPS)");
        }
        if !self.records {
            return Some(
                "rustls keeps this connection's keys (no secret extraction, or GIONG_TLS_RECORDS=rustls)",
            );
        }
        if !(self.vault && vault::use_vault() && vault::protected()) {
            return Some("this thread has no protection key for the vault");
        }
        None
    }

    /// Moves a connection whose handshake is over from rustls to
    /// [`Records`], when it may and nothing is in the way: rustls holds no
    /// received bytes (`partial` is empty) and nothing has failed.
    fn take_records(&mut self) {
        if !self.records || !self.partial.is_empty() || self.failed.is_some() || self.peer_closed {
            return;
        }
        let Some(common) = self.common_state() else {
            return;
        };
        if common.is_handshaking() {
            return;
        }
        let takes = records::takes(common.protocol_version(), common.negotiated_cipher_suite());
        // Once: a connection records do not take (TLS 1.2, another
        // provider's suite) stays with rustls.
        self.records = false;
        if !takes {
            return;
        }
        let taken = match mem::replace(&mut self.side, Side::Moving) {
            Side::Server(c) => Records::server(c.conn, c.traffic, self.vault),
            Side::Client(c) => Records::client(*c, self.vault),
            other => {
                self.side = other;
                return;
            }
        };
        match taken {
            Ok(records) => self.side = Side::Records(Box::new(records)),
            // rustls refused after the checks above said it would not. Its
            // connection is gone: the stream fails.
            Err(e) => self.failed = Some(e),
        }
    }

    /// The connection is idle: memory it can build again goes back (the
    /// record keys, once [`Records`] has the connection).
    pub(crate) fn idle(&mut self) {
        if let Side::Records(records) = &mut self.side {
            records.idle();
        }
    }

    /// Appends the connection's state for another process (see
    /// `crate::handoff`), with `received`, bytes that arrived after those
    /// this connection holds and were not processed, as the ciphertext to
    /// open next. `Err` with the reason when the connection cannot move now.
    ///
    /// `out` is grown once, before the first secret is in it: growing it
    /// later would free a copy of them that nobody wipes.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    pub(crate) fn export(&self, received: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        let records = self.exportable()?;
        let unopened = self.partial.len() + received.len();
        out.reserve_exact(crate::handoff::HEADER_LEN + records.export_len() + 4 + unopened);
        let reserved = out.capacity();
        crate::handoff::header(out);
        records.export(out);
        out.extend_from_slice(&(unopened as u32).to_be_bytes());
        out.extend_from_slice(&self.partial);
        out.extend_from_slice(received);
        debug_assert_eq!(out.capacity(), reserved);
        Ok(())
    }

    /// Whether [`export`](Self::export) would work now, without writing the
    /// secrets anywhere.
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    pub(crate) fn can_export(&self) -> Result<(), &'static str> {
        self.exportable().map(drop)
    }

    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    fn exportable(&self) -> Result<&Records, &'static str> {
        let Side::Records(records) = &self.side else {
            return Err("the connection is not TLS 1.3 with its keys in the process");
        };
        if self.closed || self.peer_closed || self.failed.is_some() {
            return Err("the connection is closing");
        }
        if !self.queued.is_empty() {
            return Err("records wait to be sent");
        }
        if !records.can_hand_over() {
            return Err("a post-handshake message is half received");
        }
        Ok(records)
    }

    /// The connection [`export`](Self::export) wrote, and the application
    /// data of the whole records among the ciphertext it carried (appended
    /// to `plain`).
    #[cfg(all(feature = "unstable-handoff", target_os = "linux"))]
    pub(crate) fn import(state: &[u8], plain: &mut Vec<u8>) -> std::io::Result<Self> {
        let mut r = crate::handoff::Reader::new(state)?;
        let records = Records::import(&mut r)?;
        let unopened = r.u32()? as usize;
        let unopened = r.take(unopened)?;
        if !r.rest().is_empty() {
            return Err(crate::handoff::invalid("bytes after its end"));
        }
        let mut user = Self {
            side: Side::Records(Box::new(records)),
            records: false,
            vault: false,
            closed: false,
            queued: Vec::new(),
            partial: Vec::new(),
            peer_closed: false,
            failed: None,
        };
        if !unopened.is_empty() {
            user.read_tls(unopened, plain).map_err(|e| {
                crate::handoff::invalid(&format!(
                    "its unopened records do not open: {}",
                    match e {
                        ReadError::Tls(e) => e.to_string(),
                        _ => "too large".into(),
                    }
                ))
            })?;
        }
        Ok(user)
    }

    /// `true` if records wait to be sent.
    pub(crate) fn wants_write(&self) -> bool {
        !self.queued.is_empty()
    }

    /// Moves the records waiting to be sent to the end of `out`.
    pub(crate) fn write_tls(&mut self, out: &mut Vec<u8>) {
        if out.is_empty() && out.capacity() < self.queued.capacity() {
            mem::swap(out, &mut self.queued);
        } else {
            out.extend_from_slice(&self.queued);
        }
        // An idle connection keeps no buffer for these.
        self.queued = Vec::new();
    }

    /// Processes received bytes: handshake messages move the handshake on
    /// (and may queue records to send), application data is appended to
    /// `plain`. Bytes of a record not complete yet are kept for the next
    /// call. After the peer's `close_notify` nothing more is read.
    pub(crate) fn read_tls(&mut self, input: &[u8], plain: &mut Vec<u8>) -> Result<(), ReadError> {
        if let Some(e) = &self.failed {
            return Err(ReadError::Tls(e.clone()));
        }
        if self.peer_closed {
            return Ok(());
        }
        if let Side::Records(_) = self.side {
            return self.read_records(input, plain);
        }
        let handshaking = self.is_handshaking();
        let res = self.read_rustls(input, plain);
        if handshaking && !self.is_handshaking() {
            // Every handshake ends on something read; rustls still has
            // the connection here, and with it what the two agreed on.
            crate::observed::count(self.key_exchange());
        }
        if res.is_ok() && self.records {
            self.take_records();
        }
        res
    }

    /// [`read_tls`](Self::read_tls), but data goes to the end of `buf` as long
    /// as that has room for it, and the rest to `plain`.
    pub(crate) fn read_tls_into(
        &mut self,
        input: &[u8],
        buf: &mut Vec<u8>,
        plain: &mut Vec<u8>,
    ) -> Result<(), ReadError> {
        let reads = self.failed.is_none() && !self.peer_closed;
        if !reads || !matches!(self.side, Side::Records(_)) {
            return self.read_tls(input, plain);
        }
        let mut input = input;
        while self.join_partial(&mut input) {
            let room = buf.capacity() - buf.len();
            let fits = plain.is_empty() && records::fitting(&self.partial, room) > 0;
            self.open_records(None, if fits { &mut *buf } else { &mut *plain })?;
        }
        let room = buf.capacity() - buf.len();
        let fits = match plain.is_empty() {
            true => records::fitting(input, room),
            false => 0,
        };
        for (records, onto) in [(&input[..fits], buf), (&input[fits..], plain)] {
            if !records.is_empty() && !self.peer_closed {
                self.open_records(Some(records), onto)?;
            }
        }
        Ok(())
    }

    /// [`read_tls`](Self::read_tls) once [`Records`] has the connection.
    #[inline]
    fn read_records(&mut self, input: &[u8], plain: &mut Vec<u8>) -> Result<(), ReadError> {
        let mut input = input;
        if !self.partial.is_empty() {
            self.read_partial(&mut input, plain)?;
        }
        if input.is_empty() || self.peer_closed {
            return Ok(());
        }
        self.open_records(Some(input), plain)
    }

    /// Opens the record whose start arrived before, once the rest of it is
    /// here, and leaves what follows it in `input`.
    // Out of line: most reads find no such record.
    #[inline(never)]
    fn read_partial(&mut self, input: &mut &[u8], plain: &mut Vec<u8>) -> Result<(), ReadError> {
        while self.join_partial(input) {
            self.open_records(None, plain)?;
        }
        Ok(())
    }

    /// Moves the rest of the record whose start arrived before from `input` to
    /// `partial`, and only that, so that the records after it are not copied.
    /// `true` if that has something to open; `false` with `input` empty, or
    /// `partial`.
    fn join_partial(&mut self, input: &mut &[u8]) -> bool {
        while !self.partial.is_empty() {
            let n = records::missing(&self.partial).min(input.len());
            if n == 0 {
                return !input.is_empty();
            }
            let (more, rest) = input.split_at(n);
            self.partial.extend_from_slice(more);
            *input = rest;
            if records::missing(&self.partial) == 0 {
                return true;
            }
        }
        false
    }

    /// Decrypts the records in `input`, or in `partial` if there is none.
    // Part of every read: a call of its own is 0.2% of a small request.
    #[inline(always)]
    fn open_records(&mut self, input: Option<&[u8]>, plain: &mut Vec<u8>) -> Result<(), ReadError> {
        let Side::Records(records) = &mut self.side else {
            unreachable!("records read without records");
        };
        let opened = records.open(input.unwrap_or(&self.partial), plain, &mut self.queued);
        match opened {
            Ok(opened) if opened.closed => {
                self.peer_closed = true;
                self.partial = Vec::new();
                Ok(())
            }
            Ok(opened) if input.is_none() => {
                if opened.used == self.partial.len() {
                    // An idle connection keeps no buffer.
                    self.partial = Vec::new();
                } else {
                    self.partial.drain(..opened.used);
                }
                Ok(())
            }
            Ok(opened) => self.keep_partial(&input.unwrap_or_default()[opened.used..]),
            Err(failure) => {
                if let Some(alert) = failure.alert {
                    records.seal_alert(alert, &mut self.queued);
                }
                self.partial = Vec::new();
                self.failed = Some(failure.error.clone());
                Err(ReadError::Tls(failure.error))
            }
        }
    }

    /// [`read_tls`](Self::read_tls) while rustls has the connection.
    fn read_rustls(&mut self, input: &[u8], plain: &mut Vec<u8>) -> Result<(), ReadError> {
        if !self.partial.is_empty() {
            let mut buf = mem::take(&mut self.partial);
            buf.extend_from_slice(input);
            let res = self.process_buffer(&mut buf, plain);
            return res.and_then(|()| self.keep_partial(&buf));
        }
        SCRATCH.with(|scratch| {
            // Processing never waits, so nothing else on this thread is
            // using the scratch buffer; `try_borrow_mut` guards it anyway.
            let mut owned;
            let mut guard = scratch.try_borrow_mut();
            let buf: &mut Vec<u8> = match guard.as_deref_mut() {
                Ok(buf) => buf,
                Err(_) => {
                    owned = Vec::new();
                    &mut owned
                }
            };
            buf.clear();
            buf.extend_from_slice(input);
            let res = self
                .process_buffer(buf, plain)
                .and_then(|()| self.keep_partial(buf));
            buf.clear();
            if buf.capacity() > SCRATCH_KEPT {
                *buf = Vec::new();
            }
            res
        })
    }

    /// Keeps `rest`, what processing left of the received bytes, for the
    /// next receive: the start of a record, or records of a handshake
    /// message whose end has not arrived. Nothing is read after the peer's
    /// `close_notify`.
    fn keep_partial(&mut self, rest: &[u8]) -> Result<(), ReadError> {
        if rest.is_empty() || self.peer_closed {
            return Ok(());
        }
        if rest.len() > MAX_PARTIAL {
            return Err(ReadError::TooLarge);
        }
        self.partial = rest.to_vec();
        Ok(())
    }

    /// Processes every complete record in `buf`, removing from its front
    /// what rustls used up.
    fn process_buffer(&mut self, buf: &mut Vec<u8>, plain: &mut Vec<u8>) -> Result<(), ReadError> {
        let mut used = 0;
        let res = match self.process(buf, &mut used, plain) {
            Ok(Stop::Idle) => Ok(()),
            Ok(Stop::EarlyData) => Err(ReadError::EarlyData),
            Err(e) => {
                self.collect_alert(buf, &mut used);
                self.failed = Some(e.clone());
                Err(ReadError::Tls(e))
            }
        };
        buf.drain(..used);
        res
    }

    /// After rustls failed on `buf`: queues the alert it has for the
    /// failure. rustls hands a queued record over before it looks at the
    /// input again, and that input must be the same bytes (`buf[*used..]`).
    /// No call is made once the alert is out: rustls would process the
    /// record that failed a second time.
    fn collect_alert(&mut self, buf: &mut [u8], used: &mut usize) {
        // A second failure means no alert was queued by the first; one may
        // be now.
        for _ in 0..2 {
            let incoming = &mut buf[*used..];
            let (discard, step) = match &mut self.side {
                Side::Server(c) => alert_step(c.process_tls_records(incoming), &mut self.queued),
                Side::Client(c) => alert_step(c.process_tls_records(incoming), &mut self.queued),
                // rustls' connection only.
                Side::Records(_) | Side::Moving => return,
            };
            *used += discard;
            if step != AlertStep::FailedAgain {
                return;
            }
        }
    }

    /// Runs rustls over `buf[*used..]` until it needs more input, queueing
    /// the records it emits and appending application data to `plain`.
    /// `used` grows by what rustls is done with.
    fn process(
        &mut self,
        buf: &mut [u8],
        used: &mut usize,
        plain: &mut Vec<u8>,
    ) -> Result<Stop, rustls::Error> {
        loop {
            let incoming = &mut buf[*used..];
            let (discard, step) = match &mut self.side {
                Side::Server(c) => {
                    // A connection that will move to records catches the
                    // secrets rustls makes on this call (see `capture`).
                    let catch = self.records && c.traffic.is_none();
                    if catch {
                        records::capture::arm();
                    }
                    let Server { conn, traffic } = &mut **c;
                    let status = conn.process_tls_records(incoming);
                    if catch {
                        *traffic = records::capture::take();
                    }
                    handle(status, &mut self.queued, plain)
                }
                Side::Client(c) => {
                    let status = c.process_tls_records(incoming);
                    handle(status, &mut self.queued, plain)
                }
                Side::Records(_) | Side::Moving => return Ok(Stop::Idle),
            };
            *used += discard;
            match step? {
                Step::Again => {}
                Step::PeerClosed => self.peer_closed = true,
                Step::Stop(stop) => return Ok(stop),
            }
        }
    }

    /// Processes what `partial` holds (nothing, usually) to collect the
    /// records rustls emitted since the last call, as after `close_notify`
    /// or an error.
    fn process_partial(&mut self, plain: &mut Vec<u8>) -> Result<(), rustls::Error> {
        let mut buf = mem::take(&mut self.partial);
        let mut used = 0;
        let res = self.process(&mut buf, &mut used, plain);
        buf.drain(..used);
        if !buf.is_empty() {
            self.partial = buf;
        }
        res.map(|_| ())
    }

    /// Encrypts all of `data`, appending the records to `out` after any
    /// record waiting to be sent (key updates come first). Returns the
    /// number of bytes appended.
    pub(crate) fn encrypt(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<usize, Refused> {
        if let Some(e) = &self.failed {
            return Err(Refused::Tls(e.clone()));
        }
        if self.records {
            self.take_records();
        }
        if let Side::Records(records) = &mut self.side {
            if self.closed {
                return Err(Refused::Closed);
            }
            // Records waiting go first (a KeyUpdate the peer asked for).
            if !self.queued.is_empty() {
                out.extend_from_slice(&self.queued);
                self.queued = Vec::new();
            }
            let start = out.len();
            return match records.seal(data, out) {
                Ok(()) => Ok(out.len() - start),
                Err(e) => {
                    out.truncate(start);
                    self.failed = Some(e.clone());
                    Err(Refused::Tls(e))
                }
            };
        }
        let start = out.len();
        let mut partial = mem::take(&mut self.partial);
        let res = self.encrypt_with(&mut partial, data, out);
        self.partial = partial;
        match res {
            Ok(()) => Ok(out.len() - start),
            Err(Refused::Exhausted) => {
                // rustls queued close_notify (TLS 1.2): collect it.
                let _ = self.process_partial(&mut Vec::new());
                Err(Refused::Exhausted)
            }
            Err(e) => Err(e),
        }
    }

    fn encrypt_with(
        &mut self,
        partial: &mut Vec<u8>,
        data: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), Refused> {
        let mut plain = Vec::new();
        loop {
            let used;
            let mut extra = 0;
            let step = match &mut self.side {
                Side::Server(c) => {
                    let status = c.process_tls_records(partial);
                    used = status.discard;
                    write_step(status, &mut extra, &mut self.queued, &mut plain, data, out)
                }
                Side::Client(c) => {
                    let status = c.process_tls_records(partial);
                    used = status.discard;
                    write_step(status, &mut extra, &mut self.queued, &mut plain, data, out)
                }
                Side::Records(_) | Side::Moving => return Err(Refused::Closed),
            };
            partial.drain(..used + extra);
            debug_assert!(plain.is_empty(), "plaintext is drained as it arrives");
            match step {
                WriteStep::Again => {}
                WriteStep::PeerClosed => self.peer_closed = true,
                WriteStep::Done => return Ok(()),
                WriteStep::Refused(Refused::Tls(e)) => {
                    self.failed = Some(e.clone());
                    return Err(Refused::Tls(e));
                }
                WriteStep::Refused(r) => return Err(r),
            }
        }
    }

    /// Queues `close_notify`, after any record waiting to be sent. Does
    /// nothing if application data cannot be sent (the handshake is not
    /// over, or `close_notify` was sent already).
    pub(crate) fn send_close_notify(&mut self) {
        if self.failed.is_some() {
            return;
        }
        if let Side::Records(records) = &mut self.side {
            if !self.closed {
                self.closed = true;
                records.seal_alert(AlertDescription::CloseNotify, &mut self.queued);
            }
            return;
        }
        let mut partial = mem::take(&mut self.partial);
        let mut queued = mem::take(&mut self.queued);
        let mut plain = Vec::new();
        for _ in 0..8 {
            let used;
            let mut extra = 0;
            let step = match &mut self.side {
                Side::Server(c) => {
                    let status = c.process_tls_records(&mut partial);
                    used = status.discard;
                    close_step(status, &mut extra, &mut queued, &mut plain)
                }
                Side::Client(c) => {
                    let status = c.process_tls_records(&mut partial);
                    used = status.discard;
                    close_step(status, &mut extra, &mut queued, &mut plain)
                }
                Side::Records(_) | Side::Moving => break,
            };
            partial.drain(..used + extra);
            match step {
                Some(true) => continue,
                Some(false) | None => break,
            }
        }
        self.partial = partial;
        self.queued = queued;
    }

    /// `true` once rustls has handed over the peer's `close_notify`.
    pub(crate) fn peer_closed(&self) -> bool {
        self.peer_closed
    }

    /// The records of a connection they have taken (for tests and fuzzing).
    #[cfg(any(test, fuzzing))]
    pub(crate) fn records_mut(&mut self) -> Option<&mut Records> {
        match &mut self.side {
            Side::Records(r) => Some(r),
            _ => None,
        }
    }

    /// Bytes held for records not complete yet (for tests).
    #[cfg(test)]
    pub(crate) fn partial_capacity(&self) -> usize {
        self.partial.capacity()
    }
}

/// Why [`User::read_tls`] failed.
pub(crate) enum ReadError {
    Tls(rustls::Error),
    /// More bytes of incomplete records than [`MAX_PARTIAL`].
    TooLarge,
    /// The client sent 0-RTT data, which is not accepted.
    EarlyData,
}

enum Step {
    Again,
    PeerClosed,
    Stop(Stop),
}

/// Handles one state of a connection that is reading: records emitted go to
/// `queued`, application data to `plain`.
fn handle<Data>(
    status: UnbufferedStatus<'_, '_, Data>,
    queued: &mut Vec<u8>,
    plain: &mut Vec<u8>,
) -> (usize, Result<Step, rustls::Error>) {
    let mut discard = status.discard;
    let state = match status.state {
        Ok(state) => state,
        Err(e) => return (discard, Err(e)),
    };
    let step = match state {
        ConnectionState::EncodeTlsData(mut data) => {
            encode(queued, |out| data.encode(out));
            Step::Again
        }
        ConnectionState::TransmitTlsData(data) => {
            // The records are in `queued`, and go out with the stream's
            // next send.
            data.done();
            Step::Again
        }
        ConnectionState::ReadTraffic(mut data) => {
            while let Some(record) = data.next_record() {
                match record {
                    Ok(record) => {
                        discard += record.discard;
                        plain.extend_from_slice(record.payload);
                    }
                    Err(e) => return (discard, Err(e)),
                }
            }
            Step::Again
        }
        ConnectionState::PeerClosed => Step::PeerClosed,
        ConnectionState::ReadEarlyData(_) => Step::Stop(Stop::EarlyData),
        // Every complete record is processed.
        ConnectionState::BlockedHandshake
        | ConnectionState::WriteTraffic(_)
        | ConnectionState::Closed => Step::Stop(Stop::Idle),
        // A state added by a later rustls: nothing more to process here.
        _ => Step::Stop(Stop::Idle),
    };
    (discard, Ok(step))
}

#[derive(PartialEq)]
enum AlertStep {
    Done,
    FailedAgain,
}

/// Handles the state rustls is in after a failure: the alert it queued is
/// encoded into `queued`.
fn alert_step<Data>(
    status: UnbufferedStatus<'_, '_, Data>,
    queued: &mut Vec<u8>,
) -> (usize, AlertStep) {
    let step = match status.state {
        Ok(ConnectionState::EncodeTlsData(mut data)) => {
            encode(queued, |out| data.encode(out));
            AlertStep::Done
        }
        Ok(_) => AlertStep::Done,
        Err(_) => AlertStep::FailedAgain,
    };
    (status.discard, step)
}

enum WriteStep {
    Again,
    PeerClosed,
    Done,
    Refused(Refused),
}

/// Handles one state of a connection that is about to encrypt `data` into
/// `out`.
fn write_step<Data>(
    status: UnbufferedStatus<'_, '_, Data>,
    discard: &mut usize,
    queued: &mut Vec<u8>,
    plain: &mut Vec<u8>,
    data: &[u8],
    out: &mut Vec<u8>,
) -> WriteStep {
    let state = match status.state {
        Ok(state) => state,
        Err(e) => return WriteStep::Refused(Refused::Tls(e)),
    };
    match state {
        ConnectionState::EncodeTlsData(mut d) => {
            encode(queued, |buf| d.encode(buf));
            WriteStep::Again
        }
        ConnectionState::TransmitTlsData(d) => {
            d.done();
            WriteStep::Again
        }
        ConnectionState::ReadTraffic(mut d) => {
            while let Some(record) = d.next_record() {
                match record {
                    Ok(record) => {
                        *discard += record.discard;
                        plain.extend_from_slice(record.payload);
                    }
                    Err(e) => return WriteStep::Refused(Refused::Tls(e)),
                }
            }
            WriteStep::Again
        }
        ConnectionState::PeerClosed => WriteStep::PeerClosed,
        ConnectionState::WriteTraffic(mut w) => {
            // Records waiting go first, as rustls' own queue would send them.
            if !queued.is_empty() {
                out.extend_from_slice(queued);
                *queued = Vec::new();
            }
            let start = out.len();
            let records = data.len().div_ceil(16 << 10).max(1);
            out.resize(start + data.len() + records * RECORD_OVERHEAD, 0);
            let res = match w.encrypt(data, &mut out[start..]) {
                Err(EncryptError::InsufficientSize(s)) => {
                    out.resize(start + s.required_size, 0);
                    w.encrypt(data, &mut out[start..])
                }
                other => other,
            };
            match res {
                Ok(n) => {
                    out.truncate(start + n);
                    WriteStep::Done
                }
                Err(EncryptError::EncryptExhausted) => {
                    out.truncate(start);
                    WriteStep::Refused(Refused::Exhausted)
                }
                Err(e) => {
                    out.truncate(start);
                    WriteStep::Refused(Refused::Tls(rustls::Error::General(e.to_string())))
                }
            }
        }
        _ => WriteStep::Refused(Refused::Closed),
    }
}

/// Handles one state of a connection that is to send `close_notify`:
/// `Some(true)` to go on, `Some(false)` when it is queued, `None` when it
/// cannot be.
fn close_step<Data>(
    status: UnbufferedStatus<'_, '_, Data>,
    discard: &mut usize,
    queued: &mut Vec<u8>,
    plain: &mut Vec<u8>,
) -> Option<bool> {
    match status.state.ok()? {
        ConnectionState::EncodeTlsData(mut d) => {
            encode(queued, |buf| d.encode(buf));
            Some(true)
        }
        ConnectionState::TransmitTlsData(d) => {
            d.done();
            Some(true)
        }
        ConnectionState::ReadTraffic(mut d) => {
            while let Some(Ok(record)) = d.next_record() {
                *discard += record.discard;
                plain.extend_from_slice(record.payload);
            }
            Some(true)
        }
        ConnectionState::PeerClosed => Some(true),
        ConnectionState::WriteTraffic(mut w) => {
            let start = queued.len();
            // As in `encode`: the alert stays queued in rustls when there
            // is no room for it, and the second call takes it.
            let res = match w.queue_close_notify(&mut queued[start..]) {
                Err(EncryptError::InsufficientSize(s)) => {
                    queued.resize(start + s.required_size, 0);
                    w.queue_close_notify(&mut queued[start..])
                }
                other => other,
            };
            match res {
                Ok(n) => queued.truncate(start + n),
                Err(_) => queued.truncate(start),
            }
            Some(false)
        }
        _ => None,
    }
}

/// Appends a record rustls emits to `queued`, making room as it asks.
fn encode(queued: &mut Vec<u8>, mut encode: impl FnMut(&mut [u8]) -> Result<usize, EncodeError>) {
    let start = queued.len();
    // Asked with no room first: rustls then says how much the record
    // needs and keeps it, and exactly that much is made (and zeroed)
    // instead of a whole record's 18 KiB for a flight of a few hundred
    // bytes.
    let res = match encode(&mut queued[start..]) {
        Err(EncodeError::InsufficientSize(s)) => {
            queued.resize(start + s.required_size, 0);
            encode(&mut queued[start..])
        }
        other => other,
    };
    match res {
        Ok(n) => queued.truncate(start + n),
        Err(_) => queued.truncate(start),
    }
}

#[cfg(test)]
mod tests {
    use rustls::unbuffered::InsufficientSizeError;

    use super::*;

    /// A stand-in for rustls with a record of `len` bytes to hand over: it
    /// refuses a buffer that is too small and says what it needs, as
    /// `EncodeTlsData::encode` does.
    fn record(
        len: usize,
        calls: &mut usize,
    ) -> impl FnMut(&mut [u8]) -> Result<usize, EncodeError> + '_ {
        move |out| {
            *calls += 1;
            if out.len() < len {
                return Err(InsufficientSizeError { required_size: len }.into());
            }
            out[..len].fill(0xa5);
            Ok(len)
        }
    }

    #[test]
    fn a_record_gets_the_room_it_asks_for_and_no_more() {
        let mut queued = vec![1, 2, 3];
        let mut calls = 0;
        encode(&mut queued, record(300, &mut calls));
        assert_eq!(calls, 2);
        assert_eq!(queued.len(), 303);
        assert_eq!(&queued[..3], &[1, 2, 3]);
        assert!(queued[3..].iter().all(|&b| b == 0xa5));
        // Not a whole record's worth (18 KiB) for 300 bytes.
        assert!(queued.capacity() < 1024, "{}", queued.capacity());

        // A flight longer than a record (a long certificate chain) fits too.
        let mut calls = 0;
        encode(&mut queued, record(40_000, &mut calls));
        assert_eq!(queued.len(), 40_303);
    }

    #[test]
    fn a_record_rustls_fails_to_hand_over_leaves_nothing_behind() {
        let mut queued = vec![1, 2, 3];
        encode(&mut queued, |_| Err(EncodeError::AlreadyEncoded));
        assert_eq!(queued, [1, 2, 3]);
    }
}
