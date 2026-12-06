//! An endpoint for the QUIC interop runner
//! (github.com/quic-interop/quic-interop-runner): the server serves the
//! files under `/www`, the client downloads `REQUESTS` into `/downloads`,
//! over HTTP/0.9 (ALPN `hq-interop`) or, for the `http3` test case, HTTP/3.
//! `ROLE` is `server` or `client`, `TESTCASE` the runner's test case; one
//! this endpoint does not take exits with 127, as the runner expects.
//! `SSLKEYLOGFILE` gets the TLS secrets, for the runner's packet traces.
//!
//! Built with `--features http3,client,giong-quic/unstable-native-quic`
//! and run with `GIONG_QUIC_ENGINE=native` it tests giong's own QUIC
//! engine; without, quinn-proto. See `interop/` for the image.
//!
//! The client takes any certificate: the runner's are made for the run.

use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use giong_http::client::Client;
use giong_http::{Request, Response, Server};
use giong_quic::{ClientConfig, Connection, Endpoint, ServerConfig, TransportConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};

/// Where the runner mounts the files to serve and the downloads; other
/// places in `QNS_WWW` and `QNS_DOWNLOADS`, to try it outside Docker.
fn dir(var: &str, default: &str) -> PathBuf {
    std::env::var_os(var).map_or_else(|| default.into(), PathBuf::from)
}

/// What a test case asks of this endpoint.
struct Case {
    h3: bool,
    chacha: bool,
    /// Client: one connection per file.
    one_per_file: bool,
    /// Client: the first file on one connection, the rest on a second
    /// that resumes the session (`early`: in 0-RTT).
    resume: bool,
    early: bool,
    /// Client: small flow control windows, raised during the transfer.
    small_windows: bool,
}

fn case(name: &str) -> Option<Case> {
    let mut c = Case {
        h3: false,
        chacha: false,
        one_per_file: false,
        resume: false,
        early: false,
        small_windows: false,
    };
    match name {
        "handshake" | "transfer" | "retry" | "ecn" | "ipv6" | "rebind-port" | "rebind-addr"
        | "amplificationlimit" | "transferloss" | "transfercorruption" | "blackhole"
        | "goodput" | "crosstraffic" => c.small_windows = name == "transfer",
        // The key update itself: `GIONG_QUIC_KEY_UPDATE_AFTER`, from
        // `run_endpoint.sh`.
        "keyupdate" => {}
        "chacha20" => c.chacha = true,
        "http3" => c.h3 = true,
        "multiconnect" | "handshakeloss" | "handshakecorruption" => c.one_per_file = true,
        "resumption" => c.resume = true,
        "zerortt" => {
            c.resume = true;
            c.early = true;
        }
        _ => return None,
    }
    Some(c)
}

fn provider(chacha: bool) -> Arc<CryptoProvider> {
    let mut p = rustls::crypto::ring::default_provider();
    if chacha {
        p.cipher_suites
            .retain(|s| s.suite() == rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);
    }
    Arc::new(p)
}

fn main() {
    let role = std::env::var("ROLE").unwrap_or_default();
    let testcase = std::env::var("TESTCASE").unwrap_or_default();
    let server = role == "server";
    let Some(c) = case(&testcase) else {
        eprintln!("test case {testcase:?} not supported");
        std::process::exit(127);
    };
    let builder = giong::Builder::new()
        .workers(1)
        .recv_buffers(256, giong::net::GRO_RECV_BUFFER);
    if server {
        let testcase = Arc::new(testcase);
        let c = Arc::new(c);
        let rt = builder.build().unwrap_or_else(|e| fail(&e));
        rt.run(move |_| {
            let (testcase, c) = (testcase.clone(), c.clone());
            async move {
                if let Err(e) = serve(&testcase, &c).await {
                    fail(&e);
                }
            }
        })
        .unwrap_or_else(|e| fail(&e));
    } else {
        builder
            .block_on(download(c))
            .and_then(|r| r)
            .unwrap_or_else(|e| fail(&e));
    }
}

fn fail(e: &io::Error) -> ! {
    eprintln!("{}: {e}", std::env::var("ROLE").unwrap_or_default());
    std::process::exit(1);
}

// ------------------------------------------------------------- server

async fn serve(testcase: &str, c: &Case) -> io::Result<()> {
    let chain = rustls::pki_types::pem::PemObject::pem_file_iter("/certs/cert.pem")
        .map_err(io::Error::other)?
        .collect::<Result<Vec<CertificateDer<'static>>, _>>()
        .map_err(io::Error::other)?;
    let key =
        <PrivateKeyDer as rustls::pki_types::pem::PemObject>::from_pem_file("/certs/priv.key")
            .map_err(io::Error::other)?;
    let mut tls = rustls::ServerConfig::builder_with_provider(provider(c.chacha))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(io::Error::other)?;
    tls.key_log = Arc::new(rustls::KeyLogFile::new());
    tls.alpn_protocols = vec![if c.h3 {
        b"h3".to_vec()
    } else {
        b"hq-interop".to_vec()
    }];
    let config = ServerConfig::new(tls)?.early_data(testcase == "zerortt");
    // Both address families where the host has IPv6, else IPv4.
    let endpoint = Endpoint::server("[::]:443".parse().unwrap(), config.clone())
        .or_else(|_| Endpoint::server("0.0.0.0:443".parse().unwrap(), config))?;
    if c.h3 {
        Server::new().serve_h3(endpoint, serve_h3).await;
        return Ok(());
    }
    while let Some(conn) = endpoint.accept().await {
        drop(giong::spawn(async move {
            let _ = serve_hq(conn).await;
        }));
    }
    Ok(())
}

async fn serve_h3(req: Request) -> Response {
    match file(req.path()) {
        Some(path) => match std::fs::read(&path) {
            Ok(data) => Response::new(200).body(data),
            Err(_) => Response::new(404).body("not found\n"),
        },
        None => Response::new(400).body("bad path\n"),
    }
}

/// The file under `/www` a request path names, or none for a path that
/// would leave it.
fn file(path: &str) -> Option<PathBuf> {
    let rel = path.trim_start_matches('/');
    if rel.is_empty() || rel.split('/').any(|p| p == ".." || p.is_empty()) {
        return None;
    }
    Some(dir("QNS_WWW", "/www").join(rel))
}

/// HTTP/0.9: a request `GET /path` on each bidirectional stream, answered
/// with the file's bytes and the end of the stream.
async fn serve_hq(conn: Connection) -> io::Result<()> {
    loop {
        let (mut send, mut recv) = conn.accept_bi().await?;
        drop(giong::spawn(async move {
            let req = recv.read_to_end(4096).await?;
            let line = String::from_utf8_lossy(&req);
            let path = line
                .trim()
                .strip_prefix("GET ")
                .map(str::trim)
                .unwrap_or_default();
            match file(path).and_then(|p| std::fs::read(p).ok()) {
                Some(data) => {
                    send.write_chunk(data.into()).await?;
                    send.finish()
                }
                None => {
                    send.reset(0x10);
                    Ok(())
                }
            }
        }));
    }
}

// ------------------------------------------------------------- client

#[derive(Debug)]
struct TakeAny(Arc<CryptoProvider>);

impl ServerCertVerifier for TakeAny {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// A file to fetch: the server's name, its address, and the path.
struct Want {
    host: String,
    addr: SocketAddr,
    path: String,
    url: String,
}

fn wants() -> io::Result<Vec<Want>> {
    let requests = std::env::var("REQUESTS").unwrap_or_default();
    requests
        .split_whitespace()
        .map(|url| {
            let rest = url
                .strip_prefix("https://")
                .ok_or_else(|| io::Error::other(format!("not an https URL: {url}")))?;
            let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
            // `host`, `host:port`, `[v6]` or `[v6]:port`.
            let (host, port) = match authority.strip_prefix('[') {
                Some(v6) => {
                    let (h, p) = v6.split_once(']').unwrap_or((v6, ""));
                    (h, p.strip_prefix(':'))
                }
                None => match authority.split_once(':') {
                    Some((h, p)) => (h, Some(p)),
                    None => (authority, None),
                },
            };
            let port: u16 = port.map_or(Ok(443), str::parse).map_err(io::Error::other)?;
            let addr = (host, port)
                .to_socket_addrs()?
                .next()
                .ok_or_else(|| io::Error::other(format!("no address for {authority}")))?;
            Ok(Want {
                host: host.to_string(),
                addr,
                path: format!("/{path}"),
                url: url.to_string(),
            })
        })
        .collect()
}

fn client_config(c: &Case) -> io::Result<ClientConfig> {
    let provider = provider(c.chacha);
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(TakeAny(provider)))
        .with_no_client_auth();
    tls.key_log = Arc::new(rustls::KeyLogFile::new());
    tls.alpn_protocols = vec![if c.h3 {
        b"h3".to_vec()
    } else {
        b"hq-interop".to_vec()
    }];
    let mut transport = TransportConfig::default().idle_timeout(Duration::from_secs(60));
    if c.small_windows {
        // Small next to the runner's files of a few MB, so the windows are
        // raised many times; 16 KiB took 16 KiB per round trip, and the
        // rebind tests' 10 MB file (also TESTCASE=transfer) ran past the
        // sim's move to a port below 1024, which ngtcp2's server drops.
        transport = transport.windows(128 << 10, 512 << 10);
    }
    Ok(ClientConfig::new(tls)?
        .transport(transport)
        .early_data(c.early))
}

async fn download(c: Case) -> io::Result<()> {
    let wants = wants()?;
    let config = client_config(&c)?;
    if c.h3 {
        return download_h3(config, &wants).await;
    }
    let Some(first) = wants.first() else {
        return Ok(());
    };
    let local: SocketAddr = if first.addr.is_ipv4() {
        "0.0.0.0:0".parse().unwrap()
    } else {
        "[::]:0".parse().unwrap()
    };
    let mut endpoint = Endpoint::client(local)?;
    let groups: Vec<&[Want]> = if c.one_per_file {
        wants.chunks(1).collect()
    } else if c.resume {
        vec![&wants[..1], &wants[1..]]
    } else {
        vec![&wants[..]]
    };
    for (k, group) in groups.into_iter().enumerate() {
        if group.is_empty() {
            continue;
        }
        let w = &group[0];
        if c.one_per_file && k > 0 {
            // A port of its own for each connection, as msquic's client does:
            // msquic's server, sent one connection after another from one
            // port, now and then ACKs a ClientHello from the client's own
            // Destination Connection ID before its ServerHello from another,
            // and the runner counts each server ID as a handshake.
            endpoint = Endpoint::client(local)?;
        }
        let conn = if c.early && k > 0 {
            endpoint.connect_early(w.addr, &w.host, &config).await?
        } else {
            endpoint.connect(w.addr, &w.host, &config).await?
        };
        fetch_all(&conn, group).await?;
        conn.close(0, b"");
        conn.flushed().await;
    }
    Ok(())
}

/// Every file of `group` on `conn`, each on a stream of its own, at once.
async fn fetch_all(conn: &Connection, group: &[Want]) -> io::Result<()> {
    let mut asks = Vec::new();
    for w in group {
        let (mut send, mut recv) = conn.open_bi().await?;
        send.write_all(format!("GET {}\r\n", w.path).as_bytes())
            .await?;
        send.finish()?;
        let name = save_as(&w.path);
        asks.push(giong::spawn(async move {
            let data = recv.read_to_end(usize::MAX).await?;
            std::fs::write(name, data)
        }));
    }
    for a in asks {
        a.await.map_err(|e| io::Error::other(format!("{e:?}")))??;
    }
    Ok(())
}

fn save_as(path: &str) -> PathBuf {
    dir("QNS_DOWNLOADS", "/downloads").join(path.rsplit('/').next().unwrap_or("index"))
}

async fn download_h3(config: ClientConfig, wants: &[Want]) -> io::Result<()> {
    let client = Client::builder().http3_prior_knowledge(config).build();
    let mut asks = Vec::new();
    for w in wants {
        let (client, url, name) = (client.clone(), w.url.clone(), save_as(&w.path));
        asks.push(giong::spawn(async move {
            let res = client.get(&url).send().await.map_err(io::Error::other)?;
            if res.status() != 200 {
                return Err(io::Error::other(format!("{url}: status {}", res.status())));
            }
            std::fs::write(name, res.into_body())
        }));
    }
    for a in asks {
        a.await.map_err(|e| io::Error::other(format!("{e:?}")))??;
    }
    Ok(())
}
