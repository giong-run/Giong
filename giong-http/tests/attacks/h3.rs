//! HTTP/3 attacks on `Server::serve_h3` (RFC 9114, RFC 9204): rapid reset
//! and MadeYouReset carried over to QUIC streams, QPACK bombs and floods of
//! encoder instructions, floods of unidirectional streams, of frames of
//! unknown types and of empty DATA frames, and the slow reader of large
//! responses (giong's own #231).
//!
//! The attacker is quinn on Tokio in the test's thread, writing HTTP/3 by
//! hand on raw QUIC streams; the server is giong on a worker of its own,
//! on whichever QUIC engine `GIONG_QUIC_ENGINE` picks.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;

use giong_http::Server;

use crate::attack::{Meter, MIB};
use crate::{App, Seen};

const MS: Duration = Duration::from_millis(1);

#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn tls() -> (rustls::ServerConfig, rustls::ClientConfig) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let der = cert.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    let mut server = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![der.clone()], key.into())
        .unwrap();
    server.alpn_protocols = vec![b"h3".to_vec()];
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der).unwrap();
    let mut client = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols = vec![b"h3".to_vec()];
    (server, client)
}

/// `serve_h3` on a worker of its own, attached to `meter`.
struct H3Target {
    addr: SocketAddr,
    seen: Arc<Seen>,
    meter: Arc<Meter>,
    client_tls: rustls::ClientConfig,
    handle: giong::Handle,
    thread: Option<JoinHandle<()>>,
}

impl H3Target {
    fn start(server: Server) -> Self {
        crate::quiet_panics::quiet_expected_panics();
        let (server_tls, client_tls) = tls();
        let seen = Arc::new(Seen::default());
        let meter = Meter::new();
        let rt = giong::Builder::new()
            .workers(1)
            .recv_buffers(64, giong::net::GRO_RECV_BUFFER)
            .shutdown_grace(Duration::from_secs(5))
            .build()
            .unwrap();
        let handle = rt.handle();
        let (tx, rx) = mpsc::channel();
        let (app, worker_meter) = (App(seen.clone()), meter.clone());
        let thread = std::thread::spawn(move || {
            rt.run(move |_| {
                let (tx, server, app, meter, tls) = (
                    tx.clone(),
                    server.clone(),
                    app.clone(),
                    worker_meter.clone(),
                    server_tls.clone(),
                );
                async move {
                    let _attached = meter.attach();
                    let endpoint = giong_quic::Endpoint::server(
                        "127.0.0.1:0".parse().unwrap(),
                        giong_quic::ServerConfig::new(tls).unwrap(),
                    )
                    .unwrap();
                    tx.send(endpoint.local_addr().unwrap()).unwrap();
                    server.serve_h3(endpoint, app).await;
                }
            })
            .unwrap();
        });
        Self {
            addr: rx.recv().unwrap(),
            seen,
            meter,
            client_tls,
            handle,
            thread: Some(thread),
        }
    }

    fn started(&self) -> usize {
        self.seen.started.load(Ordering::SeqCst)
    }

    /// Runs `attack` on a quinn connection to the server, on Tokio.
    fn attack<F, Fut>(&self, transport: quinn::TransportConfig, attack: F)
    where
        F: FnOnce(quinn::Connection) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(self.client_tls.clone()).unwrap();
        let addr = self.addr;
        rt.block_on(async move {
            let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let mut config = quinn::ClientConfig::new(Arc::new(crypto));
            config.transport_config(Arc::new(transport));
            endpoint.set_default_client_config(config);
            let conn = endpoint.connect(addr, "localhost").unwrap().await.unwrap();
            attack(conn.clone()).await;
            conn.close(0u32.into(), b"");
            let _ = tokio::time::timeout(Duration::from_secs(2), endpoint.wait_idle()).await;
        });
    }
}

impl Drop for H3Target {
    fn drop(&mut self) {
        self.handle.shutdown();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// ----------------------------------------------------------- HTTP/3 by hand

fn varint(out: &mut Vec<u8>, v: u64) {
    match v {
        0..=63 => out.push(v as u8),
        64..=16_383 => out.extend_from_slice(&(v as u16 | 0x4000).to_be_bytes()),
        16_384..=1_073_741_823 => out.extend_from_slice(&(v as u32 | 0x8000_0000).to_be_bytes()),
        _ => out.extend_from_slice(&(v | 0xc000_0000_0000_0000).to_be_bytes()),
    }
}

fn h3_frame(out: &mut Vec<u8>, kind: u64, payload: &[u8]) {
    varint(out, kind);
    varint(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

/// A QPACK prefixed integer (RFC 7541, section 5.1).
fn qint(out: &mut Vec<u8>, first: u8, n: u32, mut value: usize) {
    let max = (1usize << n) - 1;
    if value < max {
        out.push(first | value as u8);
        return;
    }
    out.push(first | max as u8);
    value -= max;
    while value >= 128 {
        out.push((value % 128) as u8 | 0x80);
        value /= 128;
    }
    out.push(value as u8);
}

/// A field line with a literal name and value (RFC 9204, section 4.5.6).
fn qliteral(out: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    qint(out, 0x20, 3, name.len());
    out.extend_from_slice(name);
    qint(out, 0, 7, value.len());
    out.extend_from_slice(value);
}

/// The field section of `method path`, without the dynamic table.
fn request_section(method: &str, path: &str) -> Vec<u8> {
    let mut s = vec![0, 0];
    qliteral(&mut s, b":method", method.as_bytes());
    qliteral(&mut s, b":scheme", b"https");
    qliteral(&mut s, b":path", path.as_bytes());
    qliteral(&mut s, b":authority", b"localhost");
    s
}

fn headers_frame(method: &str, path: &str) -> Vec<u8> {
    let mut out = Vec::new();
    h3_frame(&mut out, 0x01, &request_section(method, path));
    out
}

/// A client control stream with an empty SETTINGS frame.
async fn control(conn: &quinn::Connection) -> quinn::SendStream {
    let mut s = conn.open_uni().await.unwrap();
    let mut out = vec![0x00];
    h3_frame(&mut out, 0x04, &[]);
    s.write_all(&out).await.unwrap();
    s
}

/// Waits for the connection to close, for `within` at most: the
/// application error code it closed with, if any.
async fn closed_with(conn: &quinn::Connection, within: Duration) -> Option<u64> {
    match tokio::time::timeout(within, conn.closed()).await {
        Ok(quinn::ConnectionError::ApplicationClosed(close)) => Some(close.error_code.into_inner()),
        Ok(other) => panic!("closed with {other}"),
        Err(_) => None,
    }
}

const H3_EXCESSIVE_LOAD: u64 = 0x0107;
const H3_FRAME_UNEXPECTED: u64 = 0x0105;
const H3_REQUEST_REJECTED: u64 = 0x010b;

// ---------------------------------------------------------------- attacks

/// Rapid reset over HTTP/3: requests are sent whole, left until their
/// handlers run, then cancelled (STOP_SENDING and RESET_STREAM, RFC 9114
/// section 4.1.1), round after round.
/// (A stream reset in the same packet as its HEADERS never reaches a
/// handler: QUIC drops its data.) QUIC's stream credit bounds the streams
/// open at a time; the server must drop each handler as its stream goes,
/// and never run more than its stream limit at once.
#[test]
fn rapid_reset_over_quic_streams() {
    let target = H3Target::start(Server::new());
    let seen = target.seen.clone();
    let mark = target.meter.start();
    target.attack(quinn::TransportConfig::default(), |conn| async move {
        let _control = control(&conn).await;
        let request = headers_frame("GET", "/wait");
        for round in 1..=50 {
            let mut open = Vec::new();
            for i in 0..100 {
                let (mut send, recv) = conn
                    .open_bi()
                    .await
                    .unwrap_or_else(|e| panic!("round {round}, stream {i}: {e}"));
                let _ = send.write_all(&request).await;
                let _ = send.finish();
                open.push((send, recv));
            }
            let until = tokio::time::Instant::now() + Duration::from_secs(10);
            while seen.started.load(Ordering::SeqCst) < round * 100
                && tokio::time::Instant::now() < until
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            for (mut send, mut recv) in open {
                let _ = send.reset(0x010c_u32.into());
                let _ = recv.stop(0x010c_u32.into());
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    });
    target.wait_handlers();
    let most = target.seen.most_running.load(Ordering::SeqCst);
    assert_eq!(target.started(), 5_000);
    assert!(most <= 100, "{most} handlers at once");
    target.meter.heap_within(&mark, 4 * MIB, "h3 rapid reset");
    // 5,000 streams: about a millisecond's work for a hundred of them.
    target.meter.cpu_within(&mark, 2_000 * MS, "h3 rapid reset");
}

/// MadeYouReset over HTTP/3: malformed requests the server must reset
/// (a field section QPACK cannot decode, DATA before HEADERS on a request
/// stream), opened one after another.
#[test]
fn made_you_reset_over_quic_streams() {
    let target = H3Target::start(Server::new());
    let mark = target.meter.start();
    target.attack(quinn::TransportConfig::default(), |conn| async move {
        let _control = control(&conn).await;
        let mut broken = Vec::new();
        // A field section that names an entry of an empty dynamic table.
        h3_frame(&mut broken, 0x01, &[0x02, 0x00, 0x80]);
        for _ in 0..3_000 {
            let Ok((mut send, recv)) = conn.open_bi().await else {
                break;
            };
            let _ = send.write_all(&broken).await;
            let _ = send.finish();
            drop(recv);
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    });
    assert_eq!(target.started(), 0);
    target.meter.heap_within(&mark, 4 * MIB, "h3 MadeYouReset");
    target
        .meter
        .cpu_within(&mark, 2_000 * MS, "h3 MadeYouReset");
}

/// A QPACK bomb: one 4 KB entry in the dynamic table the server offers
/// (`qpack_table_size`), then field sections that name it thousands of
/// times. Bound by `max_head_size` decoded.
#[test]
fn qpack_bomb() {
    let target = H3Target::start(Server::new().qpack_table_size(4096));
    let mark = target.meter.start();
    target.attack(quinn::TransportConfig::default(), |conn| async move {
        let _control = control(&conn).await;
        let mut encoder = conn.open_uni().await.unwrap();
        let mut out = vec![0x02];
        // Set Dynamic Table Capacity 4096, then insert x-bomb: 4000 bytes.
        qint(&mut out, 0x20, 5, 4096);
        qint(&mut out, 0x40, 5, 6);
        out.extend_from_slice(b"x-bomb");
        qint(&mut out, 0, 7, 4000);
        out.extend_from_slice(&[b'b'; 4000]);
        encoder.write_all(&out).await.unwrap();
        let mut tasks = Vec::new();
        for _ in 0..50 {
            // Required Insert Count 1 (encoded 2 with 128 entries at most),
            // base 1, then 7,000 references to the entry.
            let mut section = vec![0x02, 0x00];
            section.extend_from_slice(&request_section("GET", "/")[2..]);
            section.extend(std::iter::repeat_n(0x80, 7_000));
            let mut frame = Vec::new();
            h3_frame(&mut frame, 0x01, &section);
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            tasks.push(tokio::spawn(async move {
                let _ = send.write_all(&frame).await;
                let _ = send.finish();
                let _ =
                    tokio::time::timeout(Duration::from_secs(5), recv.read_to_end(1 << 20)).await;
            }));
        }
        for task in tasks {
            let _ = task.await;
        }
        drop(encoder);
    });
    assert_eq!(target.started(), 0, "a handler saw a bomb");
    target.meter.heap_within(&mark, 2 * MIB, "QPACK bomb");
    target.meter.cpu_within(&mark, 300 * MS, "QPACK bomb");
}

/// A flood of QPACK encoder instructions: entries inserted and duplicated
/// as fast as the stream carries them, far more than the table holds.
#[test]
fn qpack_encoder_instruction_flood() {
    let target = H3Target::start(Server::new().qpack_table_size(4096));
    let mark = target.meter.start();
    target.attack(quinn::TransportConfig::default(), |conn| async move {
        let _control = control(&conn).await;
        let mut encoder = conn.open_uni().await.unwrap();
        let mut out = vec![0x02];
        qint(&mut out, 0x20, 5, 4096);
        for i in 0..200_000 {
            if i % 2 == 0 {
                qint(&mut out, 0x40, 5, 1);
                out.push(b'a');
                qint(&mut out, 0, 7, 100);
                out.extend_from_slice(&[b'v'; 100]);
            } else {
                // Duplicate the newest entry.
                qint(&mut out, 0x00, 5, 0);
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(20), encoder.write_all(&out)).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    });
    target
        .meter
        .heap_within(&mark, 2 * MIB, "QPACK instruction flood");
    target
        .meter
        .cpu_within(&mark, 500 * MS, "QPACK instruction flood");
}

/// Unidirectional streams of types nobody knows (RFC 9114, section 6.2.3:
/// to be ignored), opened by the thousand.
#[test]
fn unknown_unidirectional_streams_by_the_thousand() {
    let target = H3Target::start(Server::new());
    let mark = target.meter.start();
    target.attack(quinn::TransportConfig::default(), |conn| async move {
        let _control = control(&conn).await;
        for i in 0..3_000u64 {
            let Ok(mut s) = conn.open_uni().await else {
                break;
            };
            let mut out = Vec::new();
            varint(&mut out, 0x1f * i + 0x21);
            out.extend_from_slice(&[0; 512]);
            let _ = s.write_all(&out).await;
            let _ = s.finish();
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    });
    target
        .meter
        .heap_within(&mark, 4 * MIB, "unknown uni streams");
    target
        .meter
        .cpu_within(&mark, 1_000 * MS, "unknown uni streams");
}

/// Frames of reserved types (to be ignored) and empty DATA frames, by the
/// hundred thousand, on a request stream and on the control stream: the
/// HTTP/3 form of CVE-2019-9518 and RUSTSEC-2026-0258.
#[test]
fn frames_that_do_no_work() {
    let target = H3Target::start(Server::new());
    let mark = target.meter.start();
    target.attack(quinn::TransportConfig::default(), |conn| async move {
        let mut control = control(&conn).await;
        // On a request stream: empty DATA frames after the HEADERS.
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let mut out = headers_frame("POST", "/echo");
        for _ in 0..200_000 {
            h3_frame(&mut out, 0x00, &[]);
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), send.write_all(&out)).await;
        let read = tokio::time::timeout(Duration::from_secs(5), recv.read_to_end(1 << 20)).await;
        assert!(
            !matches!(read, Ok(Ok(_))),
            "a stream of 200,000 empty DATA frames was answered"
        );
        // On the control stream: reserved frame types.
        let mut out = Vec::new();
        for i in 0..200_000u64 {
            h3_frame(&mut out, 0x1f * (i % 1000) + 0x21, &[]);
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), control.write_all(&out)).await;
        let code = closed_with(&conn, Duration::from_secs(5)).await;
        assert_eq!(code, Some(H3_EXCESSIVE_LOAD), "the control stream flood");
    });
    target
        .meter
        .heap_within(&mark, 2 * MIB, "frames that do no work");
    target
        .meter
        .cpu_within(&mark, 500 * MS, "frames that do no work");
}

/// A second SETTINGS frame on the control stream, and a DATA frame there:
/// connection errors, not ignored.
#[test]
fn control_stream_frames_out_of_place() {
    let target = H3Target::start(Server::new());
    target.attack(quinn::TransportConfig::default(), |conn| async move {
        let mut control = control(&conn).await;
        let mut out = Vec::new();
        h3_frame(&mut out, 0x04, &[]);
        control.write_all(&out).await.unwrap();
        let code = closed_with(&conn, Duration::from_secs(5)).await;
        assert_eq!(code, Some(H3_FRAME_UNEXPECTED), "a second SETTINGS");
    });
}

/// The slow reader of large responses over HTTP/3 (giong's #231 of
/// November 2026: one connection made the server hold 959 MiB): stream
/// windows of 64 bytes, a hundred 1 MB responses asked for.
#[test]
fn slow_read_of_large_responses() {
    let target = H3Target::start(Server::new());
    let mut transport = quinn::TransportConfig::default();
    // Room for the server's control stream (its SETTINGS) and little more.
    transport.stream_receive_window(64u32.into());
    let mark = target.meter.start();
    let seen = target.seen.clone();
    let held_started = Arc::new(AtomicUsize::new(0));
    let held = held_started.clone();
    target.attack(transport, |conn| async move {
        let _control = control(&conn).await;
        let request = headers_frame("GET", "/bytes?n=1000000");
        let mut streams = Vec::new();
        for _ in 0..100 {
            let (mut send, recv) = conn.open_bi().await.unwrap();
            send.write_all(&request).await.unwrap();
            send.finish().unwrap();
            streams.push((send, recv));
        }
        // Held for two seconds once the server serves them, however slow
        // the machine is to get there.
        let until = tokio::time::Instant::now() + Duration::from_secs(30);
        while seen.started.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        held.store(seen.started.load(Ordering::SeqCst), Ordering::SeqCst);
        drop(streams);
    });
    target.wait_handlers();
    // While the client takes nothing, handlers beyond the connection's
    // budget for unsent responses (1 MiB by default) wait for room: a few
    // run, not a hundred. Once the client goes, waiting handlers are woken
    // and dropped; how many start on the way depends on timing.
    let held = held_started.load(Ordering::SeqCst);
    assert!(
        (1..50).contains(&held),
        "{held} handlers ran while the client read nothing"
    );
    // 100 MB asked for.
    target
        .meter
        .heap_within(&mark, 24 * MIB, "h3 slow read of large responses");
}

impl H3Target {
    fn wait_handlers(&self) {
        let until = std::time::Instant::now() + Duration::from_secs(60);
        while self.seen.running.load(Ordering::SeqCst) > 0 {
            assert!(std::time::Instant::now() < until, "handlers still running");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Reads a QUIC varint at the start of `bytes`: its value and length.
fn read_varint(bytes: &[u8]) -> Option<(u64, usize)> {
    let first = *bytes.first()?;
    let len = 1usize << (first >> 6);
    let raw = bytes.get(..len)?;
    let mut v = u64::from(first & 0x3f);
    for &b in &raw[1..] {
        v = v << 8 | u64::from(b);
    }
    Some((v, len))
}

/// Ranges of a file past its end over HTTP/3 (IIS2Bleed, CVE-2026-145705,
/// whose over-read was in HTTP.sys's HTTP/2 and HTTP/3 paths only): each
/// after a large response of `SECRET` on another stream of the same
/// connection. The client gets the HEADERS frame, a DATA frame announcing
/// the length asked for, what the file has from the offset and nothing
/// else, then a reset stream. See `files.rs` for the HTTP/1.1 and HTTP/2
/// tests.
#[test]
fn file_ranges_past_the_end_send_only_the_file_over_http3_iis2bleed() {
    crate::served_file();
    let target = H3Target::start(Server::new());
    // A reset stream may drop what arrived before the reset unread (RFC
    // 9000, section 3.2), and quinn does: small stream windows make the
    // server send the file in steps the client reads as they come, before
    // the reset.
    let mut transport = quinn::TransportConfig::default();
    transport.stream_receive_window(512u32.into());
    target.attack(transport, |conn| async move {
        let _control = control(&conn).await;
        let mut read = 0;
        for &(offset, len) in crate::files::RANGES {
            let what = format!("HTTP/3, {len} bytes from {offset}");
            let secret = async {
                let (mut send, mut recv) = conn.open_bi().await.unwrap();
                send.write_all(&headers_frame("GET", "/secret?n=300000"))
                    .await
                    .unwrap();
                send.finish().unwrap();
                recv.read_to_end(1 << 20).await.unwrap()
            };
            let got = secret.await;
            assert!(got.len() > 300_000, "{what}: the secret response was cut");

            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(&headers_frame("GET", &format!("/file?o={offset}&n={len}")))
                .await
                .unwrap();
            send.finish().unwrap();
            let mut got = Vec::new();
            let reset = loop {
                match tokio::time::timeout(
                    Duration::from_secs(20),
                    recv.read_chunk(64 * 1024, true),
                )
                .await
                .unwrap_or_else(|_| panic!("{what}: the stream is still open"))
                {
                    Ok(Some(chunk)) => got.extend_from_slice(&chunk.bytes),
                    Ok(None) => break false,
                    Err(_) => break true,
                }
            };
            assert!(reset, "{what}: a body cut short ended as if it were whole");
            eprintln!("{what}: {} bytes before the reset", got.len());
            read += got.len();
            if got.is_empty() {
                continue;
            }
            // HEADERS, then the DATA frame's type and length.
            let (kind, a) = read_varint(&got).unwrap();
            let (headers_len, b) = read_varint(&got[a..]).unwrap();
            assert_eq!(kind, 0x01, "{what}: no HEADERS frame first");
            let rest = &got[a + b + headers_len as usize..];
            if rest.is_empty() {
                continue;
            }
            let (kind, a) = read_varint(rest).unwrap();
            let (data_len, b) = read_varint(&rest[a..]).unwrap();
            assert_eq!(
                (kind, data_len),
                (0x00, len),
                "{what}: not one DATA frame of the range"
            );
            crate::files::only_the_file(&rest[a + b..], offset, &what);
        }
        // Else the test checked nothing.
        assert!(read > 0, "no range came before its reset");
    });
}

/// The status of a response from its first frame, a HEADERS frame whose
/// field section starts with `:status` as giong-http writes it: the
/// static entry for 200, or a literal with the static name and three
/// digits.
fn status_of(response: &[u8]) -> Option<u16> {
    let (kind, a) = read_varint(response)?;
    let (len, b) = read_varint(response.get(a..)?)?;
    if kind != 0x01 {
        return None;
    }
    let section = response.get(a + b..a + b + len as usize)?;
    match section.get(2..)? {
        [0xd9, ..] => Some(200),
        [0x5f, 0x09, 0x03, digits @ ..] => std::str::from_utf8(digits.get(..3)?).ok()?.parse().ok(),
        _ => None,
    }
}

/// An encoder stream that sets the table's capacity to 4,096 bytes and
/// inserts one entry of exactly that size (32, a name of 11 and a value
/// of 4,053 bytes): the largest field one byte can name. The server has the
/// entry when this returns: sections that name it before that wait for it,
/// and more of them than the server lets wait close the connection, which
/// is what a lost packet of this stream did. With it come the server's
/// streams, open for as long as they are held.
async fn accordion_entry(conn: &quinn::Connection) -> (quinn::SendStream, Vec<quinn::RecvStream>) {
    let mut encoder = conn.open_uni().await.unwrap();
    let mut out = vec![0x02];
    qint(&mut out, 0x20, 5, 4096);
    qint(&mut out, 0x40, 5, 11);
    out.extend_from_slice(b"x-accordion");
    qint(&mut out, 0, 7, 4053);
    out.extend_from_slice(&[b'a'; 4053]);
    encoder.write_all(&out).await.unwrap();
    let mut streams = Vec::new();
    let increment = async {
        loop {
            let mut stream = conn.accept_uni().await.unwrap();
            let mut byte = [0];
            stream.read_exact(&mut byte).await.unwrap();
            let decoder = byte == [0x03];
            if decoder {
                stream.read_exact(&mut byte).await.unwrap();
            }
            streams.push(stream);
            if decoder {
                return byte;
            }
        }
    };
    let increment = tokio::time::timeout(Duration::from_secs(20), increment).await;
    // Insert Count Increment, 1 (RFC 9204, 4.4.3).
    assert_eq!(increment, Ok([0x01]), "the server takes the entry");
    (encoder, streams)
}

/// QPACK "header accordions" (FoxIO, October 2026; CVE-2025-64702 in
/// quic-go, CVE-2026-12523 in quiche): a field section a few kilobytes
/// long that unfolds into far more, because a server bound the encoded
/// section and built the decoded fields before it looked at their size.
/// Two folds, in sections as long as the server reads (just under
/// `max_head_size` encoded): 65,000 references to one 4 KB entry of the
/// dynamic table, 264 MB decoded from 65 KB, and 65,000 references to the
/// longest entry of the static table (`strict-transport-security`, 69
/// bytes; quic-go's advisory: about 50 times the encoded size from static
/// entries), which needs no table from the server at all.
///
/// Each field counts against `max_head_size` as it is decoded and nothing
/// past the limit is kept, so a section costs what its bytes cost to
/// walk: every one is answered with 431, no handler runs.
#[test]
fn qpack_header_accordions_cve_2025_64702() {
    const SECTIONS: usize = 20;
    let target = H3Target::start(Server::new().qpack_table_size(4096));
    let mark = target.meter.start();
    let refused = Arc::new(AtomicUsize::new(0));
    let count = refused.clone();
    target.attack(quinn::TransportConfig::default(), |conn| async move {
        let _control = control(&conn).await;
        let encoder = accordion_entry(&conn).await;
        // One after another, so that the bound below is on what decoding
        // one section holds (`qpack_bomb` sends its 50 at once).
        for i in 0..SECTIONS {
            // Dynamic: Required Insert Count 1 (encoded 2 with 128 entries
            // at most), base 1, the entry by its relative index 0. Static:
            // entry 58.
            let (prefix, reference) = if i % 2 == 0 {
                ([0x02, 0x00], 0x80)
            } else {
                ([0x00, 0x00], 0xc0 | 58)
            };
            let mut section = prefix.to_vec();
            section.extend_from_slice(&request_section("GET", "/")[2..]);
            section.extend(std::iter::repeat_n(reference, 65_000));
            let mut frame = Vec::new();
            h3_frame(&mut frame, 0x01, &section);
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            let _ = send.write_all(&frame).await;
            let _ = send.finish();
            let read = recv.read_to_end(1 << 20);
            if let Ok(Ok(response)) = tokio::time::timeout(Duration::from_secs(20), read).await {
                if status_of(&response) == Some(431) {
                    count.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        drop(encoder);
    });
    assert_eq!(target.started(), 0, "a handler saw an accordion");
    assert_eq!(
        refused.load(Ordering::SeqCst),
        SECTIONS,
        "accordions answered with 431"
    );
    // 2.7 GB decoded from 1.3 MB; a section of 65 KB is held twice while
    // it is read (the stream's buffer, then the frame).
    target.meter.heap_within(&mark, MIB, "QPACK accordions");
    target.meter.cpu_within(&mark, 500 * MS, "QPACK accordions");
}

/// The accordion from a client that knows the limit: on each of the 100
/// streams it may open, 15 references to the 4 KB entry and 3 KB more, a
/// head just under `max_head_size` that the server accepts and keeps, and
/// then a body that never comes. Each stream holds 64 KB, 61 KB of them
/// for 15 bytes sent.
/// The heads count against the worker's budget for requests
/// (`max_buffered_request_bytes`), past 4 KiB each: the streams that do
/// not fit are refused with H3_REQUEST_REJECTED, the others answered with
/// 408 when `request_timeout` is up. Until December 2026 heads did not
/// count over HTTP/3 either: all 100 streams were held, 64 KB each.
#[test]
fn accordions_just_under_the_head_limit() {
    const STREAMS: usize = 100;
    const BUDGET: u64 = MIB;
    let server = Server::new()
        .qpack_table_size(4096)
        .max_buffered_request_bytes(BUDGET as usize)
        .request_timeout(Duration::from_secs(3));
    let target = H3Target::start(server);
    let mark = target.meter.start();
    let (timed_out, rejected) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let counts = (timed_out.clone(), rejected.clone());
    target.attack(quinn::TransportConfig::default(), |conn| async move {
        let _control = control(&conn).await;
        let encoder = accordion_entry(&conn).await;
        // 16 x (11 + 4,053 + 32) is 64 KiB less 32 bytes: the pseudo-header
        // fields would not fit beside 16, so 15 and a literal for the rest.
        let mut section = vec![0x02, 0x00];
        section.extend_from_slice(&request_section("POST", "/echo")[2..]);
        section.extend(std::iter::repeat_n(0x80, 15));
        qliteral(&mut section, b"x-rest", &[b'r'; 3_000]);
        let mut frame = Vec::new();
        h3_frame(&mut frame, 0x01, &section);
        let mut tasks = Vec::new();
        for _ in 0..STREAMS {
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            let (frame, counts) = (frame.clone(), counts.clone());
            tasks.push(tokio::spawn(async move {
                let _ = send.write_all(&frame).await;
                // No end of stream: a body may follow, and never does.
                let read = recv.read_to_end(1 << 20);
                match tokio::time::timeout(Duration::from_secs(30), read).await {
                    Ok(Ok(response)) if status_of(&response) == Some(408) => {
                        counts.0.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(Err(quinn::ReadToEndError::Read(quinn::ReadError::Reset(code))))
                        if code.into_inner() == H3_REQUEST_REJECTED =>
                    {
                        counts.1.fetch_add(1, Ordering::SeqCst);
                    }
                    other => eprintln!("an accordion stream ended with {other:?}"),
                }
                drop(send);
            }));
        }
        for task in tasks {
            let _ = task.await;
        }
        drop(encoder);
    });
    let (timed_out, rejected) = (
        timed_out.load(Ordering::SeqCst),
        rejected.load(Ordering::SeqCst),
    );
    eprintln!(
        "attack cost: accordions under the limit: {timed_out} held until 408, {rejected} rejected"
    );
    // The budget, 4 KiB of each head that does not count, and what a QUIC
    // connection with 100 streams costs on its own (2 MiB, as above).
    let bound = BUDGET + STREAMS as u64 * 4096 + 2 * MIB;
    target
        .meter
        .heap_within(&mark, bound, "accordions under the limit");
    assert_eq!(target.started(), 0, "a handler ran without its body");
    assert_eq!(timed_out + rejected, STREAMS, "streams answered or refused");
    assert!(rejected > 0, "every head fit a budget of {BUDGET} bytes");
    target
        .meter
        .cpu_within(&mark, 500 * MS, "accordions under the limit");
}

/// Streams opened and reset before the server takes any: the client gives
/// no unidirectional stream, so `serve_h3` waits for its control stream (up
/// to `write_timeout`) and takes no request stream meanwhile. They count
/// against `max_streams` until it does.
#[test]
fn streams_reset_before_the_server_takes_them() {
    let target = H3Target::start(Server::new());
    let mark = target.meter.start();
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_uni_streams(0u32.into());
    let opened = Arc::new(AtomicUsize::new(0));
    let count = opened.clone();
    let start = std::time::Instant::now();
    target.attack(transport, |conn| async move {
        while count.load(Ordering::SeqCst) < 100_000 && start.elapsed().as_secs() < 25 {
            let open = tokio::time::timeout(Duration::from_millis(500), conn.open_bi());
            let Ok(Ok((mut send, mut recv))) = open.await else {
                break;
            };
            count.fetch_add(1, Ordering::SeqCst);
            let _ = send.reset(1u32.into());
            let _ = recv.stop(1u32.into());
        }
    });
    let opened = opened.load(Ordering::SeqCst);
    target.meter.heap_within(&mark, MIB, "h3 streams not taken");
    assert!(opened <= 100, "{opened} streams opened, none taken");
}

/// Downloads the client does not read use up its connection's window and
/// the server's send buffer; once it cancels them, a response that waited
/// for room goes out at once. Otherwise it would wait until the writes of the
/// others time out, a minute after they stood still.
#[test]
fn cancelled_downloads_let_the_next_response_go() {
    const WINDOW: u64 = 15 << 20;
    let target = H3Target::start(Server::new().write_timeout(Duration::from_secs(60)));
    let mut transport = quinn::TransportConfig::default();
    transport.stream_receive_window((6u32 << 20).into());
    transport.receive_window((WINDOW as u32).into());
    let took = Arc::new(std::sync::Mutex::new(None));
    let result = took.clone();
    target.attack(transport, |conn| async move {
        let _control = control(&conn).await;
        let mut paused = Vec::new();
        // 15 MiB go to the client. Gióng's engine takes 8 MiB more, and what
        // is left (680 kB) is under the budget past which no handler runs:
        // the next response waits for room. quinn-proto takes nothing past
        // the client's window, and the next handler waits.
        for _ in 0..4 {
            let (mut send, recv) = conn.open_bi().await.unwrap();
            let get = headers_frame("GET", "/bytes?n=6200000");
            send.write_all(&get).await.unwrap();
            send.finish().unwrap();
            paused.push((send, recv));
        }
        // Until nothing more comes: 1.5 s under ThreadSanitizer, and several
        // times that beside other tests.
        let still = async {
            let mut got = 0;
            loop {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let now = conn.stats().udp_rx.bytes;
                if now == got && now > WINDOW {
                    break;
                }
                got = now;
            }
        };
        let still = tokio::time::timeout(Duration::from_secs(40), still).await;
        still.expect("the client's window is used up");
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let get = headers_frame("GET", "/bytes?n=10");
        send.write_all(&get).await.unwrap();
        send.finish().unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let start = std::time::Instant::now();
        for (_, recv) in &mut paused {
            let _ = recv.stop(0x010c_u32.into());
        }
        let read = tokio::time::timeout(Duration::from_secs(20), recv.read_to_end(1 << 20)).await;
        *result.lock().unwrap() = Some((start.elapsed(), matches!(read, Ok(Ok(_)))));
    });
    let (took, ok) = took.lock().unwrap().unwrap();
    assert!(ok, "no response {took:?} after the others were cancelled");
}
