//! What a `tracing` subscriber gets to see of giong's own engine: the
//! connections, their ends and why, the clients turned away.
#![cfg(feature = "unstable-native-quic")]

use std::cell::Cell;
use std::fmt::{Debug, Write};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use giong_quic::{ClientConfig, Connection, Endpoint, ServerConfig, TransportConfig};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

/// Each event as a line: its level, its text, its fields.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<String>>>);

struct Line(String, String);

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        } else {
            write!(self.1, " {}={value:?}", field.name()).unwrap();
        }
    }
}

impl Subscriber for Lines {
    fn enabled(&self, of: &Metadata<'_>) -> bool {
        of.target().starts_with("giong_quic")
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut line = Line(String::new(), String::new());
        event.record(&mut line);
        let level = event.metadata().level();
        let line = format!("{level} {}:{}", line.0, line.1);
        self.0.lock().unwrap().push(line);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

impl Lines {
    /// The one line that says `what`.
    fn one(&self, what: &str) -> String {
        let all = self.0.lock().unwrap();
        let found: Vec<_> = all.iter().filter(|line| line.contains(what)).collect();
        assert_eq!(found.len(), 1, "{what:?} in {all:#?}");
        found[0].clone()
    }

    async fn wait_for(&self, what: &str) {
        for _ in 0..500 {
            if self.0.lock().unwrap().iter().any(|l| l.contains(what)) {
                return;
            }
            giong::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no {what:?} in {:#?}", self.0.lock().unwrap());
    }
}

/// Whether this process runs the engine that is tested here.
fn native() -> bool {
    std::env::var_os("GIONG_QUIC_ENGINE").is_some_and(|engine| engine == "native")
}

fn seen<F: std::future::Future>(test: impl FnOnce(Lines) -> F) {
    if native() {
        let lines = Lines::default();
        let _guard = tracing::subscriber::set_default(lines.clone());
        giong::block_on(test(lines));
    }
}

#[test]
fn on_the_native_engine() {
    if !native() {
        let mut all = std::process::Command::new(std::env::current_exe().unwrap());
        assert!(all
            .env("GIONG_QUIC_ENGINE", "native")
            .status()
            .unwrap()
            .success());
    }
}

fn ends(server: TransportConfig, client: TransportConfig) -> (Endpoint, Endpoint, ClientConfig) {
    let made = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let (cert, key) = (made.cert.pem(), made.key_pair.serialize_pem());
    let config = ServerConfig::from_pem(cert.as_bytes(), key.as_bytes())
        .unwrap()
        .alpn(&[b"x"])
        .transport(server);
    let any = "127.0.0.1:0".parse().unwrap();
    let to = ClientConfig::with_root_pem(cert.as_bytes())
        .unwrap()
        .alpn(&[b"x"])
        .transport(client);
    let server = Endpoint::server(any, config).unwrap();
    (server, Endpoint::client(any).unwrap(), to)
}

async fn connect(server: &Endpoint, client: &Endpoint, to: &ClientConfig) -> [Connection; 2] {
    let at = server.local_addr().unwrap();
    let conn = client.connect(at, "localhost", to).await.unwrap();
    [conn, server.accept().await.unwrap()]
}

#[test]
fn a_connection_and_its_end_are_told_on_both_sides() {
    seen(|lines| async move {
        let (server, client, to) = ends(TransportConfig::default(), TransportConfig::default());
        let [ours, _theirs] = connect(&server, &client, &to).await;
        let (at, from) = (server.local_addr().unwrap(), client.local_addr().unwrap());
        let (c, s) = (lines.one("side=Client"), lines.one("side=Server"));
        assert!(c.contains(&format!("to={at}")), "{c}");
        assert!(s.contains(&format!("to={from}")), "{s}");
        ours.close(7, b"enough\nDEBUG a line of its own");
        lines.wait_for("the peer closed the connection").await;
        for what in [
            "DEBUG closing the connection",
            "DEBUG the peer closed the connection",
        ] {
            let line = lines.one(what);
            // What the peer says stays in its place.
            assert!(
                line.contains("code=7 app=true reason=\"enough\\nDEBUG"),
                "{line}"
            );
        }
    });
}

/// The name of the connection a line tells of.
fn conn(line: &str) -> &str {
    let name = line.split_whitespace().find(|w| w.starts_with("conn="));
    name.unwrap_or_else(|| panic!("no name in {line}"))
}

#[test]
fn a_connection_that_times_out_says_so() {
    seen(|lines| async move {
        let idle = TransportConfig::default().idle_timeout(Duration::from_millis(200));
        let (server, client, to) = ends(TransportConfig::default(), idle);
        let [ours, _theirs] = connect(&server, &client, &to).await;
        assert!(ours.accept_uni().await.is_err());
        let line = lines.one("side=Client");
        // Both ends have one name for it.
        assert_eq!(conn(&line), conn(&lines.one("side=Server")));
        let all = lines.0.lock().unwrap();
        let mut over = all.iter().filter(|line| line.contains("timed out"));
        assert!(over.any(|l| conn(l) == conn(&line)), "{all:#?}");
    });
}

#[test]
fn the_peer_does_not_choose_how_long_a_line_is() {
    seen(|lines| async move {
        let (server, client, to) = ends(TransportConfig::default(), TransportConfig::default());
        let [ours, theirs] = connect(&server, &client, &to).await;
        ours.close(1, &[1; 1000]);
        assert!(theirs.accept_uni().await.is_err());
        let line = lines.one("the peer closed the connection");
        assert!(line.contains("length=1000"), "{line}");
        assert!(line.len() < 1000, "{} bytes: {line}", line.len());

        // A server that speaks many versions, none of them ours.
        let socket = giong::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = socket.local_addr().unwrap();
        giong::spawn(async move {
            let (first, from) = socket.recv_from().await.unwrap();
            let ids = 1 + usize::from(first[5]);
            let (dcid, scid) = (
                &first[5..5 + ids],
                &first[5 + ids..][..1 + usize::from(first[5 + ids])],
            );
            let mut answer = [&[0x80, 0, 0, 0, 0], scid, dcid].concat();
            for n in 0..300u32 {
                answer.extend((0xff00_0100 + n).to_be_bytes());
            }
            socket.send_to(answer, from).await.0.unwrap();
        });
        assert!(client.connect(at, "localhost", &to).await.is_err());
        let line = lines.one("the server speaks no version of ours");
        assert!(line.contains("offered=[ff000100, ff000101,"), "{line}");
        assert!(line.contains("count=300") && line.len() < 300, "{line}");
    });
}

/// A client's packet that comes from elsewhere, and the next that does not.
#[test]
fn a_client_that_is_followed_and_comes_back_is_told_both_ways() {
    seen(|lines| async move {
        let (server, client, to) = ends(TransportConfig::default(), TransportConfig::default());
        let bind = || Rc::new(giong::net::UdpSocket::bind("127.0.0.1:0").unwrap());
        // What the server sends elsewhere is lost.
        let (front, back, elsewhere) = (bind(), bind(), bind());
        let (at, server_at) = (front.local_addr().unwrap(), server.local_addr().unwrap());
        let from_elsewhere = Rc::new(Cell::new(false));
        let (once, sender) = (from_elsewhere.clone(), elsewhere.clone());
        let client_at = client.local_addr().unwrap();
        let (up, down) = (front.clone(), back.clone());
        giong::spawn(async move {
            loop {
                let (packet, _) = up.recv_from().await.unwrap();
                let through = if once.take() { &sender } else { &down };
                through.send_to(packet.to_vec(), server_at).await.0.unwrap();
            }
        });
        let (from, there) = (back.local_addr().unwrap(), elsewhere.local_addr().unwrap());
        giong::spawn(async move {
            loop {
                let (packet, _) = back.recv_from().await.unwrap();
                front.send_to(packet.to_vec(), client_at).await.0.unwrap();
            }
        });
        let ours = client.connect(at, "localhost", &to).await.unwrap();
        let theirs = server.accept().await.unwrap();
        for moved in [false, true, false] {
            // What is still on its way goes the old way.
            giong::time::sleep(Duration::from_millis(100)).await;
            from_elsewhere.set(moved);
            let mut stream = ours.open_uni().await.unwrap();
            stream.write_all(b"here").await.unwrap();
            theirs.accept_uni().await.unwrap();
        }
        let line = lines.one("another address");
        assert!(line.ends_with(&format!("from={from} to={there}")), "{line}");
        let line = lines.one("back at its last address");
        assert!(line.ends_with(&format!("from={there} to={from}")), "{line}");
        assert_eq!(theirs.remote_addr(), from);
    });
}

#[test]
fn a_datagram_that_starts_no_connection_is_told_with_its_sender() {
    seen(|lines| async move {
        let (server, _client, _to) = ends(TransportConfig::default(), TransportConfig::default());
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        // A long header with two connection IDs, of a version nobody speaks,
        // then of version 1 in too few bytes and with nothing that opens.
        for (version, size, what) in [
            (0x1a2a_3a4a_u32, 1200, "a version not spoken here"),
            (1, 600, "why=\"less than 1,200 bytes\""),
            (1, 1200, "why=\"it does not open\""),
        ] {
            let mut first = [&[0xc0][..], &version.to_be_bytes(), &[8]].concat();
            first.extend([1; 8]);
            first.push(8);
            first.extend([2; 8]);
            first.extend([0, 0x40, 64]);
            first.resize(size, 0);
            socket
                .send_to(&first, server.local_addr().unwrap())
                .unwrap();
            lines.wait_for(what).await;
            let from = format!("from={}", socket.local_addr().unwrap());
            assert!(lines.one(what).contains(&from));
        }
    });
}
