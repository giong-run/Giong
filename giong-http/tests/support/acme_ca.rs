//! A certificate authority that speaks ACME, for tests: what Let's Encrypt
//! does on its good days, and on request what one does on a bad day. It
//! checks names for real, by TLS-ALPN-01 on the ports it is given, and
//! counts what it is asked. It does not verify the signatures of requests:
//! the runs against Pebble do (tests/acme_pebble.rs).

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use giong::net::TcpListener;
use giong_http::{Request, Response, Server};
use giong_json::{json, Value};
use giong_tls::sibling::acme::{base64url, from_base64url, sha256};
use giong_tls::{Certificates, TlsAcceptor, TlsConnector};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct};

pub const DAY: Duration = Duration::from_secs(24 * 3600);

/// How the authority behaves; change it at any time.
#[derive(Default)]
pub struct Behaviour {
    /// The ports a name has to answer on, all of them; a check waits until
    /// there are some.
    pub ports: Vec<u16>,
    /// The renewal window of the first certificate, the second, ... as
    /// (start, end) from now in seconds; the last stands for all later
    /// ones. Empty: no advice.
    pub windows: Vec<(i64, i64)>,
    /// How long certificates live; 90 days if zero.
    pub life: Duration,
    /// How much of that has passed when they are issued.
    pub age: Duration,
    /// Leaves the last name of an order out of its certificate.
    pub forgets_a_name: bool,
    /// Answers with this instead, for paths that start with the text.
    pub instead: Vec<(&'static str, u16, String)>,
    /// ... once this many certificates have been issued.
    pub instead_after: usize,
    /// Refuses every nth nonce.
    pub bad_nonce: usize,
    /// Refuses an order that names the certificate it replaces.
    pub refuse_replaces: bool,
    /// Called with the number of each request before it is answered.
    pub before: Option<Box<dyn FnMut(usize) + Send>>,
}

#[derive(Default)]
struct State {
    behaviour: Behaviour,
    nonces: HashSet<String>,
    count: usize,
    /// "newOrder", "finalize", ... in the order they came.
    log: Vec<String>,
    thumbprints: Vec<String>,
    orders: Vec<Order>,
    /// The number of each issued certificate, by its name in ARI.
    issued: HashMap<String, usize>,
    replaced: HashSet<String>,
}

struct Order {
    names: Vec<String>,
    request: Value,
    /// For each name: pending, processing, valid or invalid.
    checks: Vec<(&'static str, String)>,
    certificate: Option<String>,
}

pub struct Ca {
    state: Arc<Mutex<State>>,
    port: u16,
    /// What its own certificate is checked with.
    pub trust: String,
    handle: giong::Handle,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Signer {
    certificate: rcgen::Certificate,
    key: rcgen::KeyPair,
}

impl Ca {
    pub fn start(behaviour: Behaviour) -> Self {
        let own = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let (trust, key) = (own.cert.pem(), own.key_pair.serialize_pem());
        let certificates = Certificates::from_pem(trust.as_bytes(), key.as_bytes()).unwrap();
        let acceptor = TlsAcceptor::with_certificates(&certificates).unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        let signer = Arc::new(Signer {
            certificate: params.self_signed(&key).unwrap(),
            key,
        });
        let state = Arc::new(Mutex::new(State {
            behaviour,
            ..State::default()
        }));
        let runtime = giong::Builder::new().workers(1).build().unwrap();
        let handle = runtime.handle();
        let (tell, told) = mpsc::channel();
        let shared = state.clone();
        let thread = std::thread::spawn(move || {
            runtime
                .run(move |_| {
                    let (shared, signer) = (shared.clone(), signer.clone());
                    let (acceptor, tell) = (acceptor.clone(), tell.clone());
                    async move {
                        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                        let port = listener.local_addr().unwrap().port();
                        tell.send(port).unwrap();
                        let handler = move |req: Request| {
                            let (shared, signer) = (shared.clone(), signer.clone());
                            async move { answer(&shared, &signer, port, &req) }
                        };
                        Server::new().serve_tls(listener, acceptor, handler).await;
                    }
                })
                .unwrap();
        });
        Self {
            state,
            port: told.recv().unwrap(),
            trust,
            handle,
            thread: Some(thread),
        }
    }

    pub fn directory(&self) -> String {
        format!("https://localhost:{}/dir", self.port)
    }

    pub fn connector(&self) -> TlsConnector {
        TlsConnector::with_root_pem(self.trust.as_bytes()).unwrap()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub fn change(&self, change: impl FnOnce(&mut Behaviour)) {
        change(&mut self.state().behaviour);
    }

    /// The requests so far that are `kind`.
    pub fn count(&self, kind: &str) -> usize {
        self.state().log.iter().filter(|k| *k == kind).count()
    }

    pub fn issued(&self) -> usize {
        self.state().issued.len()
    }

    /// The payloads of the orders so far.
    pub fn orders(&self) -> Vec<Value> {
        self.state()
            .orders
            .iter()
            .map(|o| o.request.clone())
            .collect()
    }
}

impl Drop for Ca {
    fn drop(&mut self) {
        self.handle.shutdown();
        let _ = self.thread.take().unwrap().join();
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

fn problem(status: u16, kind: &str, detail: &str) -> Response {
    let v = json!({"type": format!("urn:ietf:params:acme:error:{kind}"), "detail": detail});
    Response::new(status)
        .header("content-type", "application/problem+json")
        .body(giong_json::to_vec(&v))
}

fn ok(status: u16, v: Value) -> Response {
    Response::new(status)
        .header("content-type", "application/json")
        .body(giong_json::to_vec(&v))
}

fn answer(shared: &Arc<Mutex<State>>, signer: &Signer, port: u16, req: &Request) -> Response {
    let mut state = lock(shared);
    state.count += 1;
    let count = state.count;
    // Out of its place while it runs: it may kill the client.
    if let Some(mut before) = state.behaviour.before.take() {
        before(count);
        state.behaviour.before = Some(before);
    }
    let path = req.path().to_owned();
    let instead = state.behaviour.instead.iter();
    let on = state.issued.len() >= state.behaviour.instead_after;
    let instead = instead
        .filter(|(prefix, ..)| on && path.starts_with(prefix))
        .map(|(_, status, body)| (*status, body.clone()))
        .next();
    static NONCES: AtomicUsize = AtomicUsize::new(1);
    let nonce = format!("nonce-{}", NONCES.fetch_add(1, Ordering::Relaxed));
    let response = match instead {
        Some((status, body)) => Response::new(status)
            .header("retry-after", "120")
            .body(body.into_bytes()),
        None => served(shared, &mut state, signer, port, req, &path),
    };
    state.nonces.insert(nonce.clone());
    response.header("replay-nonce", &nonce)
}

fn served(
    shared: &Arc<Mutex<State>>,
    state: &mut State,
    signer: &Signer,
    port: u16,
    req: &Request,
    path: &str,
) -> Response {
    let base = format!("https://localhost:{port}");
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    state.log.push(parts[0].to_owned());
    if req.method() != "POST" {
        return match parts[..] {
            ["dir"] => {
                let mut v = json!({
                    "newNonce": format!("{base}/nonce"),
                    "newAccount": format!("{base}/account"),
                    "newOrder": format!("{base}/newOrder"),
                    "meta": {"profiles": {"classic": "the usual", "shortlived": "six days"}},
                });
                if !state.behaviour.windows.is_empty() {
                    v["renewalInfo"] = json!(format!("{base}/advice"));
                }
                ok(200, v)
            }
            ["nonce"] => Response::new(200),
            ["advice", id] => {
                let Some(n) = state.issued.get(id) else {
                    return problem(404, "malformed", "no such certificate");
                };
                let windows = &state.behaviour.windows;
                let (start, end) = windows[(*n).min(windows.len() - 1)];
                ok(
                    200,
                    json!({"suggestedWindow": {"start": rfc3339(start), "end": rfc3339(end)}}),
                )
            }
            _ => Response::new(404),
        };
    }

    let body = giong_json::parse_bytes(req.body()).unwrap();
    let part = |key: &str| from_base64url(body[key].as_str().unwrap()).unwrap();
    let protected = giong_json::parse_bytes(&part("protected")).unwrap();
    assert_eq!(protected["alg"], "ES256");
    assert_eq!(protected["url"], format!("{base}{path}"));
    assert_eq!(part("signature").len(), 64);
    let nonce = protected["nonce"].as_str().unwrap();
    let known = state.nonces.remove(nonce);
    let every = state.behaviour.bad_nonce;
    if !known || (every > 0 && state.count % every == 0) {
        return problem(400, "badNonce", "that nonce is no good");
    }
    let payload = part("payload");
    let payload = match &payload[..] {
        b"" => Value::Null,
        text => giong_json::parse_bytes(text).unwrap(),
    };
    if path == "/account" {
        assert_eq!(payload["termsOfServiceAgreed"], true);
        let thumbprint = base64url(&sha256(protected["jwk"].to_string().as_bytes()));
        let known = state.thumbprints.iter().position(|t| *t == thumbprint);
        let id = known.unwrap_or_else(|| {
            state.thumbprints.push(thumbprint);
            state.thumbprints.len() - 1
        });
        return ok(
            if known.is_some() { 200 } else { 201 },
            json!({"status": "valid"}),
        )
        .header("location", format!("{base}/account/{id}"));
    }
    let account = protected["kid"].as_str().unwrap();
    let account: usize = account.rsplit('/').next().unwrap().parse().unwrap();
    let thumbprint = state.thumbprints[account].clone();

    if path == "/newOrder" {
        if let Some(replaces) = payload["replaces"].as_str() {
            if state.behaviour.refuse_replaces || !state.replaced.insert(replaces.to_owned()) {
                return problem(409, "alreadyReplaced", "that one has been replaced");
            }
        }
        let names: Vec<String> = payload["identifiers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["value"].as_str().unwrap().to_owned())
            .collect();
        let checks = names.iter().map(|_| ("pending", String::new())).collect();
        state.orders.push(Order {
            names,
            request: payload,
            checks,
            certificate: None,
        });
        let n = state.orders.len() - 1;
        return ok(201, order_json(state, &base, n))
            .header("location", format!("{base}/order/{n}"));
    }
    let n: usize = parts[1].parse().unwrap();
    match parts[0] {
        "order" => ok(200, order_json(state, &base, n)),
        "authorization" => {
            let i: usize = parts[2].parse().unwrap();
            let order = &state.orders[n];
            let (status, error) = &order.checks[i];
            let mut challenge = json!({
                "type": "tls-alpn-01",
                "status": status,
                "url": format!("{base}/challenge/{n}/{i}"),
                "token": token(n, i),
            });
            if *status == "invalid" {
                challenge["error"] = json!({
                    "type": "urn:ietf:params:acme:error:connection",
                    "detail": error,
                });
            }
            let other = json!({"type": "http-01", "url": "https://localhost/", "token": "x"});
            ok(
                200,
                json!({
                    "status": if *status == "processing" { "pending" } else { status },
                    "identifier": {"type": "dns", "value": order.names[i]},
                    "challenges": [other, challenge],
                }),
            )
        }
        "challenge" => {
            let i: usize = parts[2].parse().unwrap();
            state.orders[n].checks[i].0 = "processing";
            let name = state.orders[n].names[i].clone();
            let digest = sha256(format!("{}.{thumbprint}", token(n, i)).as_bytes());
            let shared = shared.clone();
            std::thread::spawn(move || {
                let mut ports = Vec::new();
                while ports.is_empty() {
                    std::thread::sleep(Duration::from_millis(10));
                    ports.clone_from(&lock(&shared).behaviour.ports);
                }
                let checked = ports.iter().try_for_each(|port| {
                    let certificate = look(*port, &name, &[b"acme-tls/1"])
                        .map_err(|e| format!("port {port}: {e}"))?;
                    let shown = certificate.windows(32).any(|w| w == digest);
                    shown.then_some(()).ok_or("another certificate".to_owned())
                });
                lock(&shared).orders[n].checks[i] = match checked {
                    Ok(()) => ("valid", String::new()),
                    Err(e) => ("invalid", e),
                };
            });
            ok(200, json!({"status": "processing"}))
        }
        "finalize" => {
            let csr = from_base64url(payload["csr"].as_str().unwrap()).unwrap();
            let order = &state.orders[n];
            assert!(order.checks.iter().all(|c| c.0 == "valid"));
            let mut names = order.names.clone();
            if state.behaviour.forgets_a_name {
                names.pop();
            }
            let serial = state.issued.len() + 1;
            let life = match state.behaviour.life {
                Duration::ZERO => 90 * DAY,
                life => life,
            };
            let start = SystemTime::now() - state.behaviour.age;
            let pem = sign(signer, names, &csr, serial, start, start + life);
            let id = giong_tls::sibling::acme::read_certificate(pem.as_bytes())
                .unwrap()
                .renewal_id
                .unwrap();
            state.issued.insert(id, serial - 1);
            state.orders[n].certificate = Some(pem);
            ok(200, order_json(state, &base, n))
        }
        "certificate" => {
            let pem = state.orders[n].certificate.clone().unwrap();
            Response::new(200)
                .header("content-type", "application/pem-certificate-chain")
                .body(pem.into_bytes())
        }
        _ => Response::new(404),
    }
}

fn token(n: usize, i: usize) -> String {
    base64url(&sha256(format!("{n} {i}").as_bytes()))
}

fn order_json(state: &State, base: &str, n: usize) -> Value {
    let order = &state.orders[n];
    let has = |status| order.checks.iter().any(|c| c.0 == status);
    let status = if order.certificate.is_some() {
        "valid"
    } else if has("invalid") {
        "invalid"
    } else if has("pending") || has("processing") {
        "pending"
    } else {
        "ready"
    };
    let checks: Vec<String> = (0..order.names.len())
        .map(|i| format!("{base}/authorization/{n}/{i}"))
        .collect();
    let mut v = json!({
        "status": status,
        "authorizations": checks,
        "finalize": format!("{base}/finalize/{n}"),
    });
    if status == "valid" {
        v["certificate"] = json!(format!("{base}/certificate/{n}"));
    }
    v
}

/// `from_now` seconds from now.
fn rfc3339(from_now: i64) -> String {
    let far = Duration::from_secs(from_now.unsigned_abs());
    let at = if from_now < 0 {
        SystemTime::now() - far
    } else {
        SystemTime::now() + far
    };
    // rcgen's time type has the calendar.
    let mut date = rcgen::date_time_ymd(1970, 1, 1);
    date += at.duration_since(SystemTime::UNIX_EPOCH).unwrap();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute(),
        date.second()
    )
}

/// The public key of a certificate request for a P-384 key.
struct Requested(Vec<u8>);

impl rcgen::PublicKeyData for Requested {
    fn der_bytes(&self) -> &[u8] {
        &self.0
    }

    fn algorithm(&self) -> &rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P384_SHA384
    }
}

fn sign(
    signer: &Signer,
    names: Vec<String>,
    csr: &[u8],
    serial: usize,
    not_before: SystemTime,
    not_after: SystemTime,
) -> String {
    // secp384r1, then a bit string of an uncompressed point.
    let before = [0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x22, 0x03, 0x62, 0x00];
    let at = csr.windows(before.len()).position(|w| w == before).unwrap() + before.len();
    for name in &names {
        assert!(csr.windows(name.len()).any(|w| w == name.as_bytes()));
    }
    let mut params = rcgen::CertificateParams::new(names).unwrap();
    params.not_before = not_before.into();
    params.not_after = not_after.into();
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&[
        1,
        (serial >> 8) as u8,
        serial as u8,
    ]));
    params.use_authority_key_identifier_extension = true;
    params
        .signed_by(
            &Requested(csr[at..at + 97].to_vec()),
            &signer.certificate,
            &signer.key,
        )
        .unwrap()
        .pem()
}

/// Takes any certificate.
#[derive(Debug)]
struct Anyone;

impl ServerCertVerifier for Anyone {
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

    #[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The certificate the server on `port` shows for `name`.
#[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
pub fn look(port: u16, name: &str, protocols: &[&[u8]]) -> io::Result<Vec<u8>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Anyone))
        .with_no_client_auth();
    config.alpn_protocols = protocols.iter().map(|p| p.to_vec()).collect();
    let name = ServerName::try_from(name.to_owned()).unwrap();
    let mut conn = ClientConnection::new(Arc::new(config), name).unwrap();
    let mut tcp = std::net::TcpStream::connect(("127.0.0.1", port))?;
    tcp.set_read_timeout(Some(Duration::from_secs(30)))?;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp)?;
    }
    tcp.flush()?;
    let shown = conn.peer_certificates().unwrap()[0].to_vec();
    conn.send_close_notify();
    let _ = conn.complete_io(&mut tcp);
    Ok(shown)
}
