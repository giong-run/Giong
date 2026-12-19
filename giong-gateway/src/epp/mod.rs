//! `giong-gateway epp`: an endpoint picker of the Gateway API Inference
//! Extension. A proxy that speaks Envoy's external processing protocol
//! (Envoy Gateway, Istio, kgateway, GKE's gateways) asks it, for each
//! request to an `InferencePool`, which pod should serve it; the picker
//! answers with the gateway's own routing ([`pick`]) over the pool's ready
//! pods, which it reads from the Kubernetes API.
//!
//! The protocol is the extension's "Endpoint Picker Protocol" (proposal
//! 004, version 1.0.0): the endpoint goes back in the
//! `x-gateway-destination-endpoint` request header and in the dynamic
//! metadata under `envoy.lb`, the proxy's subset of endpoints comes in the
//! request's metadata under `envoy.lb.subset_hint`, and the endpoint that
//! served comes back under `envoy.lb`.

#[cfg(any(test, fuzzing))]
pub(crate) mod fuzz;
mod kube;
mod pick;
mod process;

use std::future::Future;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, SystemTime};

use giong::net::TcpListener;
use giong_grpc::health::Health;

use crate::error::{Error, ErrorKind};
use crate::{DEFAULT_MAX_BODY, DEFAULT_MAX_WAIT};

/// The port proxies reach a picker on, and the port of its health service.
const GRPC_PORT: u16 = 9002;
const HEALTH_PORT: u16 = 9003;
/// How often a picker asked for port 0 lets the machine pick one, when
/// another program holds each pick on IPv4.
const PORT_PICKS: u32 = 16;
/// How long the certificate the picker makes for itself is valid.
const CERTIFICATE_DAYS: u64 = 3650;
/// The streams a second one connection of a proxy may cancel. Envoy ends
/// every stream to an external processor with a reset, however the request
/// went, so this is the requests a second one connection may carry: far
/// above what one worker of a proxy sends. At giong-http's default (100,
/// against clients that open streams only to cancel them) Envoy lost its
/// connection every 200 requests, and with it the requests in flight.
const PROXY_RESETS: u32 = 1 << 20;

/// The flags of `giong-gateway epp`, for its usage.
#[doc(hidden)]
pub const EPP_USAGE: &str = "\
giong-gateway epp --pool-name <name> [--pool-namespace <namespace>]

An endpoint picker of the Gateway API Inference Extension: a proxy asks it,
over Envoy's external processing protocol, which pod of an InferencePool a
request goes to. It keeps a conversation on the pod whose prompt cache
holds it and spreads the rest by load. Runs in the cluster, next to the pool.

  --pool-name <name>            the InferencePool to pick for
  --pool-namespace <namespace>  its namespace (default: the picker's own)
  --grpc-port <port>            where proxies reach the picker (default: 9002)
  --grpc-health-port <port>     gRPC health checks: liveness, readiness
                                (default: 9003)
  --secure-serving <true|false> serve the proxies over TLS (default: true)
  --cert-path <folder>          tls.crt and tls.key to serve with (default: a
                                certificate the picker signs itself)
  --pod-limit <requests>        requests a pod takes at once; one more waits
                                (default: no limit)
  --max-wait <seconds>          how long a request waits for a pod under the
                                limit before it gets 429 (default: 30)
  --max-body <bytes>            the longest request body read for its prompt;
                                a longer one goes by load (default: 16 MiB)
  --kube-api <url>              the Kubernetes API, for a picker outside a
                                pod: http://127.0.0.1:8001 with kubectl proxy
";

/// `giong-gateway epp`: the picker of one pool. For the command; not part
/// of the API.
#[doc(hidden)]
#[derive(Clone)]
pub struct Epp {
    inner: Arc<Inner>,
}

struct Inner {
    pool: String,
    access: kube::Access,
    grpc_port: u16,
    health_port: u16,
    /// The certificate and key to serve with, PEM; `None` without TLS.
    tls: Option<(Vec<u8>, Vec<u8>)>,
    max_body: usize,
    pods: Arc<pick::Pods>,
    health: Health,
    /// Whether a worker follows the pool's pods already.
    follows: AtomicBool,
    /// The ports a worker bound last: the proxies', health's.
    bound: [AtomicU16; 2],
}

fn config(detail: impl Into<String>) -> Error {
    Error::new(ErrorKind::Config, detail)
}

fn number<T: std::str::FromStr>(name: &str, value: &str) -> Result<T, Error> {
    value
        .parse()
        .map_err(|_| config(format!("--{name} {value:?} is not a number it can be")))
}

impl Epp {
    /// The picker `args` describe (the command line after `epp`).
    ///
    /// # Errors
    ///
    /// `GIONG-E4400` for a flag that is unknown, given twice, without a
    /// value or with one it cannot have, and for a certificate that cannot
    /// be read or made. `GIONG-E4421` outside a pod without `--kube-api`.
    pub fn from_args(args: &[String]) -> Result<Epp, Error> {
        const FLAGS: &[&str] = &[
            "pool-name",
            "pool-namespace",
            "grpc-port",
            "grpc-health-port",
            "secure-serving",
            "cert-path",
            "pod-limit",
            "max-wait",
            "max-body",
            "kube-api",
        ];
        let mut values: Vec<(&str, &str)> = Vec::new();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let Some(flag) = arg.strip_prefix("--") else {
                return Err(config(format!("epp takes flags only, not {arg:?}")));
            };
            let (name, inline) = match flag.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (flag, None),
            };
            let Some(&known) = FLAGS.iter().find(|f| **f == name) else {
                return Err(config(format!("epp has no flag --{name}")));
            };
            let value = match inline {
                Some(value) => value,
                None => it
                    .next()
                    .map(String::as_str)
                    .ok_or_else(|| config(format!("--{known} needs a value")))?,
            };
            if values.iter().any(|(n, _)| *n == known) {
                return Err(config(format!("--{known} is given twice")));
            }
            values.push((known, value));
        }
        let get = |name: &str| values.iter().find(|(n, _)| *n == name).map(|(_, v)| *v);

        let pool = get("pool-name")
            .filter(|p| !p.is_empty())
            .ok_or_else(|| config("epp needs --pool-name, the InferencePool to pick for"))?
            .to_string();
        let mut access = match get("kube-api") {
            Some(api) => {
                if !(api.starts_with("http://") || api.starts_with("https://")) {
                    return Err(config(format!(
                        "--kube-api {api:?} is not an http:// or https:// URL"
                    )));
                }
                kube::Access {
                    api: api.trim_end_matches('/').to_string(),
                    token_file: None,
                    ca_file: None,
                    namespace: "default".to_string(),
                }
            }
            None => kube::Access::from_pod()?,
        };
        if let Some(namespace) = get("pool-namespace").filter(|n| !n.is_empty()) {
            access.namespace = namespace.to_string();
        }
        let secure = match get("secure-serving") {
            None | Some("true") => true,
            Some("false") => false,
            Some(other) => {
                return Err(config(format!(
                    "--secure-serving is true or false, not {other:?}"
                )))
            }
        };
        let tls = match (secure, get("cert-path")) {
            (false, Some(_)) => {
                return Err(config("--cert-path has no use with --secure-serving false"))
            }
            (false, None) => None,
            (true, Some(folder)) => {
                let read = |file: &str| {
                    let path = PathBuf::from(folder).join(file);
                    std::fs::read(&path)
                        .map_err(|e| config(format!("{} cannot be read: {e}", path.display())))
                };
                Some((read("tls.crt")?, read("tls.key")?))
            }
            (true, None) => {
                // Proxies reach a picker over TLS without checking who it
                // is, so any certificate does: one for the names a Service
                // of this pool would have.
                let name = format!("{pool}-epp");
                let service = format!("{name}.{}.svc", access.namespace);
                let (certificate, key) = giong_tls::sibling::self_signed(
                    &[&service, &name, "localhost"],
                    SystemTime::now(),
                    Duration::from_secs(CERTIFICATE_DAYS * 86_400),
                )
                .map_err(|e| config(e.to_string()))?;
                Some((certificate.into_bytes(), key.into_bytes()))
            }
        };
        if let Some((certificate, key)) = &tls {
            // Checked here once, so that a worker's own copy cannot fail.
            giong_tls::Certificates::from_pem(certificate, key).map_err(|e| {
                config(format!(
                    "the certificate and key to serve with are not a pair: {e}"
                ))
            })?;
        }
        let pod_limit = match get("pod-limit") {
            Some(text) => match number::<u32>("pod-limit", text)? {
                0 => return Err(config("--pod-limit 0 would refuse every request")),
                n => Some(n),
            },
            None => None,
        };
        let max_wait = match get("max-wait") {
            Some(text) => Duration::from_secs(number("max-wait", text)?),
            None => DEFAULT_MAX_WAIT,
        };
        let max_body = match get("max-body") {
            Some(text) => number("max-body", text)?,
            None => DEFAULT_MAX_BODY,
        };
        let grpc_port = match get("grpc-port") {
            Some(text) => number("grpc-port", text)?,
            None => GRPC_PORT,
        };
        let health_port = match get("grpc-health-port") {
            Some(text) => number("grpc-health-port", text)?,
            None => HEALTH_PORT,
        };
        if grpc_port == health_port && grpc_port != 0 {
            return Err(config(
                "--grpc-port and --grpc-health-port are one port: the health service is \
                 already on the proxies' port, and needs its own without TLS for the kubelet",
            ));
        }

        // What a probe asks for: `liveness` from the start, `readiness`
        // and the service itself once the pool's pods are read.
        let health = Health::new();
        health.set("liveness", true);
        health.set("readiness", false);
        health.set(
            proto::envoy::service::ext_proc::v3::external_processor::NAME,
            false,
        );
        Ok(Epp {
            inner: Arc::new(Inner {
                pool,
                access,
                grpc_port,
                health_port,
                tls,
                max_body,
                pods: pick::Pods::new(pod_limit, max_wait),
                health,
                follows: AtomicBool::new(false),
                bound: [AtomicU16::new(0), AtomicU16::new(0)],
            }),
        })
    }

    /// Serves the picker from this worker, until the runtime shuts down.
    /// Call it from every worker: they share the ports, and the first one
    /// follows the pool's pods for all.
    ///
    /// Not cancel safe in a useful way: dropped, it stops serving.
    ///
    /// # Errors
    ///
    /// `GIONG-E4400` when a port cannot be bound. `GIONG-E4421` when the
    /// cluster's certificate authority cannot be read.
    pub async fn serve(&self) -> Result<(), Error> {
        use proto::envoy::service::ext_proc::v3::external_processor as service;

        let inner = &self.inner;
        let grpc = listen(inner.grpc_port)?;
        let health = listen(inner.health_port)?;
        for (listeners, bound) in [&grpc, &health].into_iter().zip(&inner.bound) {
            let port = listeners[0].local_addr().map_or(0, |a| a.port());
            bound.store(port, Ordering::Relaxed);
        }
        if !inner.follows.swap(true, Ordering::Relaxed) {
            let kube = kube::Kube::new(inner.access.clone())?;
            let this = self.clone();
            giong::spawn(async move {
                let inner = &this.inner;
                let ready = |synced: bool| {
                    inner.health.set("readiness", synced);
                    inner.health.set(service::NAME, synced);
                };
                kube.follow(&inner.pool, inner.pods.clone(), ready).await;
            });
        }

        // The kubelet's gRPC probes speak no TLS: health has a port of
        // its own, without it.
        let probes = giong_grpc::Server::new().add(inner.health.service());
        for listener in health {
            let probes = probes.clone();
            giong::spawn(async move { giong_http::Server::new().serve(listener, probes).await });
        }

        let picker = giong_grpc::Server::new()
            .add(service::ExternalProcessorServer::new(process::Picker::new(
                inner.pods.clone(),
                inner.max_body,
            )))
            .add(inner.health.service());
        // A stream's first window is a share of the body limit: with it at
        // the largest prompt read, a proxy sends a piece of a body (up to
        // 62,000 bytes) without waiting for more window.
        let server = giong_http::Server::new()
            .max_stream_resets(PROXY_RESETS)
            .max_body_size(inner.max_body.max(DEFAULT_MAX_BODY));
        let server = &server;
        let acceptor = match &inner.tls {
            Some((certificate, key)) => {
                let certificates = giong_tls::Certificates::from_pem(certificate, key)
                    .map_err(|e| config(format!("the certificate cannot be served: {e}")))?;
                let acceptor = giong_tls::TlsAcceptor::with_certificates(&certificates)
                    .map_err(|e| config(format!("the certificate cannot be served: {e}")))?;
                Some(acceptor)
            }
            None => None,
        };
        let serving = grpc.into_iter().map(|listener| {
            let (acceptor, picker) = (acceptor.clone(), picker.clone());
            let one: Pin<Box<dyn Future<Output = ()> + '_>> = Box::pin(async move {
                match acceptor {
                    Some(acceptor) => server.serve_tls(listener, acceptor, picker).await,
                    None => server.serve(listener, picker).await,
                }
            });
            one
        });
        each(serving.collect()).await;
        Ok(())
    }

    /// The ports the picker serves on, once it does: the proxies', and
    /// health's. For tests, which ask for port 0.
    pub fn ports(&self) -> (u16, u16) {
        let [grpc, health] = &self.inner.bound;
        (grpc.load(Ordering::Relaxed), health.load(Ordering::Relaxed))
    }
}

/// Listeners on `port` of every address. One on `[::]` takes IPv4 too on
/// Linux and macOS as they come. Where it takes IPv6 alone (Windows, and
/// Linux with `net.ipv6.bindv6only`), a second one takes IPv4 on the same
/// port. A machine without IPv6 gets the IPv4 one alone.
fn listen(port: u16) -> Result<Vec<TcpListener>, Error> {
    use std::io::ErrorKind::{AddrInUse, PermissionDenied};

    let refused = |e: std::io::Error| config(format!("cannot listen on port {port}: {e}"));
    // For port 0 the machine picks the port with the IPv6 listener, and
    // another program may hold that one on IPv4: then it picks again.
    let mut picks = if port == 0 { PORT_PICKS } else { 1 };
    loop {
        picks -= 1;
        let Ok(v6) = TcpListener::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port))) else {
            return TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
                .map(|v4| vec![v4])
                .map_err(refused);
        };
        if !v6_alone() {
            return Ok(vec![v6]);
        }
        let picked = v6.local_addr().map_err(refused)?.port();
        match TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, picked))) {
            Ok(v4) => return Ok(vec![v6, v4]),
            // Another program holds the port on IPv4 (Windows says either,
            // by how that program bound it).
            Err(e) if matches!(e.kind(), AddrInUse | PermissionDenied) => {
                if picks == 0 {
                    return Err(refused(e));
                }
            }
            // The machine has no IPv4.
            Err(_) => return Ok(vec![v6]),
        }
    }
}

/// Whether a listener on `[::]` takes IPv6 alone on this machine, so that
/// IPv4 needs a listener of its own.
fn v6_alone() -> bool {
    cfg!(windows)
        || std::fs::read_to_string("/proc/sys/net/ipv6/bindv6only").is_ok_and(|v| v.trim() == "1")
}

/// Runs every one of `all` until each has ended.
async fn each(mut all: Vec<Pin<Box<dyn Future<Output = ()> + '_>>>) {
    std::future::poll_fn(|cx| {
        all.retain_mut(|one| one.as_mut().poll(cx).is_pending());
        if all.is_empty() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

/// Envoy's external processing messages and service, generated from
/// `proto/envoy/service/ext_proc/v3/external_processor.proto` by
/// giong-grpc-build (`tests/generated.rs` keeps the file current).
#[allow(missing_docs, unreachable_pub, clippy::all)]
mod proto {
    include!("generated.rs");
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use giong_grpc::health::{check, ServingStatus};
    use giong_grpc::{CallOptions, Channel};

    use super::kube::tests::{a_pod, serve, Fake, POOL};
    use super::proto::envoy::service::ext_proc::v3 as ext;
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| a.to_string()).collect()
    }

    fn refused(list: &[&str]) -> String {
        match Epp::from_args(&args(list)) {
            Ok(_) => panic!("{list:?} was taken"),
            Err(e) => {
                assert_eq!(e.kind(), ErrorKind::Config, "{list:?}");
                e.to_string()
            }
        }
    }

    #[test]
    fn flags_are_checked_before_anything_is_served() {
        const API: [&str; 2] = ["--kube-api", "http://127.0.0.1:8001"];
        fn with<'a>(more: &[&'a str]) -> Vec<&'a str> {
            let mut all = vec!["--pool-name", "qwen"];
            all.extend_from_slice(&API);
            all.extend_from_slice(more);
            all
        }
        assert!(refused(&API).contains("--pool-name"));
        assert!(refused(&["qwen"]).contains("flags only"));
        assert!(refused(&with(&["--pool"])).contains("no flag --pool"));
        assert!(refused(&with(&["--grpc-port"])).contains("needs a value"));
        assert!(refused(&with(&["--pool-name=other"])).contains("given twice"));
        assert!(refused(&with(&["--grpc-port", "70000"])).contains("not a number"));
        assert!(refused(&with(&["--pod-limit", "0"])).contains("every request"));
        assert!(refused(&with(&["--secure-serving", "yes"])).contains("true or false"));
        assert!(refused(&with(&["--grpc-health-port", "9002"])).contains("one port"));
        assert!(refused(&["--pool-name", "qwen", "--kube-api", "127.0.0.1:8001"]).contains("URL"));
        assert!(
            refused(&with(&["--secure-serving", "false", "--cert-path", "/x"])).contains("no use")
        );
        assert!(refused(&with(&["--cert-path", "/nonexistent/giong"])).contains("tls.crt"));

        let epp = Epp::from_args(&args(&with(&[
            "--pool-namespace=models",
            "--pod-limit",
            "8",
            "--max-wait=5",
        ])))
        .unwrap();
        assert_eq!(epp.inner.access.namespace, "models");
        assert_eq!((epp.inner.grpc_port, epp.inner.health_port), (9002, 9003));
        assert!(epp.inner.tls.is_some());
        assert_eq!(epp.inner.health.get("liveness"), Some(true));
        assert_eq!(epp.inner.health.get("readiness"), Some(false));
    }

    /// A Kubernetes API with the pool `qwen` in `models` and two ready
    /// pods, and a picker for it on ports of the machine's choice.
    async fn picker(more: &[&str]) -> Epp {
        let fake = Rc::new(RefCell::new(Fake {
            pool: Some(POOL.to_string()),
            pods: vec![
                a_pod("a", "10.0.0.1", "True", ""),
                a_pod("b", "10.0.0.2", "True", ""),
            ],
            ..Default::default()
        }));
        let api = serve(fake);
        let mut list = vec![
            "--pool-name",
            "qwen",
            "--pool-namespace",
            "models",
            "--kube-api",
            &api,
            "--grpc-port",
            "0",
            "--grpc-health-port",
            "0",
        ];
        list.extend_from_slice(more);
        let epp = Epp::from_args(&args(&list)).unwrap();
        let serving = epp.clone();
        giong::spawn(async move { serving.serve().await.unwrap() });
        while epp.ports().1 == 0 {
            giong::time::sleep(Duration::from_millis(1)).await;
        }
        epp
    }

    /// Waits until the health service behind `channel` says `service`
    /// takes calls.
    async fn serving(channel: &Channel, service: &str) {
        let started = std::time::Instant::now();
        loop {
            let status = check(channel, service, CallOptions::new()).await.unwrap();
            if status == ServingStatus::Serving {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{service} stayed {status:?}"
            );
            giong::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// One request without a body through the picker: the endpoint it
    /// names.
    async fn pick_once(channel: Channel) -> String {
        use ext::processing_request::Request;
        use ext::processing_response::ResponseView;

        let client = ext::external_processor::ExternalProcessorClient::new(channel);
        let (mut requests, mut responses) = client.process(CallOptions::new());
        let headers = ext::HttpHeaders {
            end_of_stream: true,
            ..Default::default()
        };
        requests
            .send(&ext::ProcessingRequest {
                request: Some(Request::RequestHeaders(&headers)),
                ..Default::default()
            })
            .await
            .unwrap();
        let received = responses.message().await.unwrap().unwrap();
        let answer = received.message().unwrap();
        let Some(ResponseView::RequestHeaders(headers)) = answer.response() else {
            panic!("not an answer to the headers: {answer:?}");
        };
        let set = headers
            .response()
            .unwrap()
            .header_mutation()
            .unwrap()
            .set_headers()
            .to_vec();
        let endpoint = String::from_utf8(set[0].header().unwrap().raw_value().to_vec()).unwrap();
        requests.finish();
        endpoint
    }

    const ENDPOINTS: [&str; 4] = [
        "10.0.0.1:8000",
        "10.0.0.1:8001",
        "10.0.0.2:8000",
        "10.0.0.2:8001",
    ];

    #[test]
    fn proxies_are_served_over_tls_and_probes_without() {
        giong::Builder::new()
            .workers(1)
            .block_on(async {
                let epp = picker(&[]).await;
                let (grpc, health) = epp.ports();

                // The kubelet's probes: alive at once, ready once the
                // pool's pods are read.
                let probes = Channel::new(&format!("http://127.0.0.1:{health}")).unwrap();
                let alive = check(&probes, "liveness", CallOptions::new())
                    .await
                    .unwrap();
                assert_eq!(alive, ServingStatus::Serving);
                serving(&probes, "readiness").await;
                serving(&probes, ext::external_processor::NAME).await;

                // A proxy, which here checks the certificate the picker
                // signed for itself (a real one does not).
                let (certificate, _) = epp.inner.tls.as_ref().unwrap();
                let connector = giong_tls::TlsConnector::with_root_pem(certificate).unwrap();
                let proxy = Channel::builder(&format!("https://localhost:{grpc}"))
                    .tls(connector)
                    .build()
                    .unwrap();
                let endpoint = pick_once(proxy.clone()).await;
                let first = endpoint.split(',').next().unwrap();
                assert!(ENDPOINTS.contains(&first), "{endpoint}");
                serving(&proxy, "readiness").await;

                // Without TLS the proxies' port answers nothing.
                let plain = Channel::new(&format!("http://127.0.0.1:{grpc}")).unwrap();
                let options = CallOptions::new().timeout(Duration::from_secs(2));
                assert!(check(&plain, "liveness", options).await.is_err());
            })
            .unwrap();
    }

    #[test]
    fn without_secure_serving_proxies_are_served_in_the_clear() {
        giong::Builder::new()
            .workers(1)
            .block_on(async {
                let epp = picker(&["--secure-serving", "false"]).await;
                let (grpc, health) = epp.ports();
                assert!(epp.inner.tls.is_none());
                let probes = Channel::new(&format!("http://127.0.0.1:{health}")).unwrap();
                serving(&probes, "readiness").await;
                let proxy = Channel::new(&format!("http://127.0.0.1:{grpc}")).unwrap();
                let endpoint = pick_once(proxy).await;
                assert!(
                    ENDPOINTS.contains(&endpoint.split(',').next().unwrap()),
                    "{endpoint}"
                );
            })
            .unwrap();
    }

    /// A listener on `[::]` takes IPv4 too on Linux and macOS, and IPv6
    /// alone on Windows: the picker's two ports answer on both all the
    /// same.
    #[test]
    fn both_ports_answer_on_ipv4_and_on_ipv6() {
        giong::Builder::new()
            .workers(1)
            .block_on(async {
                let epp = picker(&["--secure-serving", "false"]).await;
                let (grpc, health) = epp.ports();
                let mut hosts = vec!["127.0.0.1"];
                // A machine without IPv6 has no `[::1]` to ask on.
                if std::net::TcpListener::bind("[::1]:0").is_ok() {
                    hosts.push("[::1]");
                }
                for host in hosts {
                    let probes = Channel::new(&format!("http://{host}:{health}")).unwrap();
                    serving(&probes, "readiness").await;
                    let proxy = Channel::new(&format!("http://{host}:{grpc}")).unwrap();
                    let endpoint = pick_once(proxy).await;
                    assert!(
                        ENDPOINTS.contains(&endpoint.split(',').next().unwrap()),
                        "{host}: {endpoint}"
                    );
                }
            })
            .unwrap();
    }

    /// Envoy ends every stream with a reset, however the request went: a
    /// request held open on the same connection outlives many times the
    /// resets giong-http allows a client by default (200 at once).
    #[test]
    fn a_proxy_that_ends_every_stream_with_a_reset_keeps_its_connection() {
        use ext::processing_request::Request;
        use ext::processing_response::ResponseView;

        giong::Builder::new()
            .workers(1)
            .block_on(async {
                let epp = picker(&["--secure-serving", "false"]).await;
                let (grpc, health) = epp.ports();
                // Until the pods are read, a request is refused (503), and
                // a refused request gets no answer to what follows it.
                let probes = Channel::new(&format!("http://127.0.0.1:{health}")).unwrap();
                serving(&probes, "readiness").await;
                let proxy = Channel::new(&format!("http://127.0.0.1:{grpc}")).unwrap();
                let client = ext::external_processor::ExternalProcessorClient::new(proxy.clone());
                let headers = ext::HttpHeaders {
                    end_of_stream: true,
                    ..Default::default()
                };
                let (mut held, mut answers) = client.process(CallOptions::new());
                held.send(&ext::ProcessingRequest {
                    request: Some(Request::RequestHeaders(&headers)),
                    ..Default::default()
                })
                .await
                .unwrap();
                let received = answers.message().await.unwrap().unwrap();
                let answer = received.message().unwrap();
                assert!(
                    matches!(answer.response(), Some(ResponseView::RequestHeaders(_))),
                    "{answer:?}"
                );

                for _ in 0..1000 {
                    let (mut requests, mut responses) = client.process(CallOptions::new());
                    requests
                        .send(&ext::ProcessingRequest {
                            request: Some(Request::RequestHeaders(&headers)),
                            ..Default::default()
                        })
                        .await
                        .unwrap();
                    responses.message().await.unwrap().unwrap();
                    // Dropped unfinished: the call is cancelled, as Envoy
                    // cancels it when the request is over.
                }

                held.send(&ext::ProcessingRequest {
                    request: Some(Request::ResponseHeaders(&headers)),
                    ..Default::default()
                })
                .await
                .unwrap();
                let received = answers.message().await.unwrap().unwrap();
                let answer = received.message().unwrap();
                assert!(
                    matches!(answer.response(), Some(ResponseView::ResponseHeaders(_))),
                    "{answer:?}"
                );
            })
            .unwrap();
    }

    /// A pool that is gone from the API: the picker stays alive, is not
    /// ready, and refuses requests with 503 and its own code.
    #[test]
    fn a_pool_that_cannot_be_read_leaves_the_picker_alive_and_not_ready() {
        use ext::processing_request::Request;
        use ext::processing_response::ResponseView;

        giong::Builder::new()
            .workers(1)
            .block_on(async {
                let api = serve(Rc::new(RefCell::new(Fake::default())));
                let epp = Epp::from_args(&args(&[
                    "--pool-name",
                    "qwen",
                    "--pool-namespace",
                    "models",
                    "--kube-api",
                    &api,
                    "--grpc-port",
                    "0",
                    "--grpc-health-port",
                    "0",
                    "--secure-serving",
                    "false",
                ]))
                .unwrap();
                let serving = epp.clone();
                giong::spawn(async move { serving.serve().await.unwrap() });
                while epp.ports().1 == 0 {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
                let (grpc, health) = epp.ports();
                giong::time::sleep(Duration::from_millis(100)).await;
                let probes = Channel::new(&format!("http://127.0.0.1:{health}")).unwrap();
                let status = |service: &'static str| {
                    let probes = probes.clone();
                    async move { check(&probes, service, CallOptions::new()).await.unwrap() }
                };
                assert_eq!(status("liveness").await, ServingStatus::Serving);
                assert_eq!(status("readiness").await, ServingStatus::NotServing);

                let proxy = Channel::new(&format!("http://127.0.0.1:{grpc}")).unwrap();
                let client = ext::external_processor::ExternalProcessorClient::new(proxy);
                let (mut requests, mut responses) = client.process(CallOptions::new());
                let headers = ext::HttpHeaders {
                    end_of_stream: true,
                    ..Default::default()
                };
                requests
                    .send(&ext::ProcessingRequest {
                        request: Some(Request::RequestHeaders(&headers)),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                let received = responses.message().await.unwrap().unwrap();
                let answer = received.message().unwrap();
                let Some(ResponseView::ImmediateResponse(refusal)) = answer.response() else {
                    panic!("not a refusal: {answer:?}");
                };
                assert_eq!(refusal.details(), "GIONG-E4420");
            })
            .unwrap();
    }
}
