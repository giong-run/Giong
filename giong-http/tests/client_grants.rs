//! Capability grants (giong's `grants`) and the client: which requests a
//! grant lets out, over which connections, and a grant's secret in a header,
//! which goes only to the origin it is bound to. All but the last is so in
//! every build: giong has grants (`giong/grants`), and this crate
//! asks them without a feature of its own.

use std::io;

use giong::error::Code;
#[cfg(feature = "unstable-grants")]
use giong::grant::{self, Secret};
use giong::grant::{is_refusal, Grant, GrantBuilder};
use giong::net::{TcpListener, TcpStream};
use giong_http::client::{Client, ErrorKind};

#[cfg(target_os = "linux")]
#[path = "../../tests/common/inside.rs"]
mod inside;

/// How often the grant refused something, which is counted with
/// `unstable-grants` alone.
fn assert_refusals(_grant: &Grant, _times: u64) {
    #[cfg(feature = "unstable-grants")]
    assert_eq!(_grant.stats().refused, _times);
}

/// Answers each request with the `Authorization` header it carried, or
/// `none`.
async fn echo_authorization(stream: TcpStream) {
    let mut buf = Vec::new();
    loop {
        let Ok(chunk) = stream.recv().await else {
            return;
        };
        if chunk.is_empty() {
            return;
        }
        buf.extend_from_slice(&chunk);
        while let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..i]).into_owned();
            buf.drain(..i + 4);
            let auth = head
                .lines()
                .find_map(|l| {
                    let (n, v) = l.split_once(':')?;
                    n.eq_ignore_ascii_case("authorization")
                        .then(|| v.trim().to_owned())
                })
                .unwrap_or_else(|| "none".to_owned());
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{auth}",
                auth.len()
            );
            if stream.write_all(response.into_bytes()).await.0.is_err() {
                return;
            }
        }
    }
}

fn source_code(e: &giong_http::client::Error) -> Option<Code> {
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        if let Some(io) = s.downcast_ref::<io::Error>() {
            return giong::error::code(io);
        }
        source = s.source();
    }
    None
}

#[cfg(feature = "unstable-grants")]
#[test]
fn a_secret_header_goes_only_to_its_origin() {
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        giong::spawn(async move {
            while let Ok(stream) = listener.accept().await {
                giong::spawn(echo_authorization(stream));
            }
        });
        let token = Secret::new("TOKEN", b"Bearer t0ken".to_vec());
        let g = Grant::builder("http")
            .connect(&format!("localhost:{port}"))
            .connect(&format!("127.0.0.1:{port}"))
            .secret(&token, &format!("localhost:{port}"))
            .build()
            .unwrap();
        g.scope(|| async {
            let client = Client::new();
            let secret = grant::secret("TOKEN")?;
            let r = client
                .get(&format!("http://localhost:{port}/"))
                .header_secret("Authorization", secret.clone())
                .send()
                .await
                .unwrap();
            assert_eq!(r.text().unwrap(), "Bearer t0ken");
            // Again, on the kept-alive connection.
            let r = client
                .get(&format!("http://localhost:{port}/again"))
                .header_secret("Authorization", secret.clone())
                .send()
                .await
                .unwrap();
            assert_eq!(r.text().unwrap(), "Bearer t0ken");
            // By address: where the connection goes is not known.
            let e = client
                .get(&format!("http://127.0.0.1:{port}/"))
                .header_secret("Authorization", secret.clone())
                .send()
                .await
                .unwrap_err();
            assert_eq!(source_code(&e), Some(Code::SecretDenied), "{e}");
            // A Host header naming another host on the same server.
            let e = client
                .get(&format!("http://localhost:{port}/"))
                .header("Host", "other.test")
                .header_secret("Authorization", secret.clone())
                .send()
                .await
                .unwrap_err();
            assert_eq!(source_code(&e), Some(Code::SecretDenied), "{e}");
            assert!(e.to_string().contains("other.test"), "{e}");
            // The same after one that names the right host: servers
            // differ in which of the two they go by.
            for second in ["other.test", "localhost:x, other.test"] {
                let e = client
                    .get(&format!("http://localhost:{port}/"))
                    .header("Host", format!("localhost:{port}"))
                    .header("Host", second)
                    .header_secret("Authorization", secret.clone())
                    .send()
                    .await
                    .unwrap_err();
                assert!(e.to_string().contains("other.test"), "{e}");
            }
            // The secret cannot be the Host header itself.
            let e = client
                .get(&format!("http://localhost:{port}/"))
                .header_secret("Host", secret)
                .send()
                .await
                .unwrap_err();
            assert!(e.to_string().contains("cannot hold a secret"), "{e}");
            Ok::<_, io::Error>(())
        })
        .await
        .unwrap();
        // Outside the grant, a handle cannot be had at all.
        let e = grant::secret("TOKEN").unwrap_err();
        assert_eq!(giong::error::code(&e), Some(Code::SecretDenied));
    });
}

/// giong-http's server answering with the request's `Authorization` header
/// and HTTP version.
#[cfg(feature = "unstable-grants")]
async fn authorization_and_version(req: giong_http::Request) -> giong_http::Response {
    let auth = req.header_str("authorization").unwrap_or("none").to_owned();
    giong_http::Response::text(format!("{auth} {}", req.version().as_str()))
}

#[cfg(feature = "unstable-grants")]
#[test]
fn a_secret_header_goes_over_http2_only_to_its_origin() {
    use giong_tls::{Certificates, TlsAcceptor, TlsConnector};
    giong::block_on(async {
        // HTTP/2 over cleartext, then over TLS.
        let plain = TcpListener::bind("127.0.0.1:0").unwrap();
        let plain_port = plain.local_addr().unwrap().port();
        giong::spawn(async move {
            giong_http::Server::new()
                .serve(plain, authorization_and_version)
                .await
        });
        let key = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "other.test".to_string(),
        ])
        .unwrap();
        let (cert, pem) = (key.cert.pem(), key.key_pair.serialize_pem());
        let acceptor = TlsAcceptor::with_certificates(
            &Certificates::from_pem(cert.as_bytes(), pem.as_bytes()).unwrap(),
        )
        .unwrap();
        let tls = TcpListener::bind("127.0.0.1:0").unwrap();
        let tls_port = tls.local_addr().unwrap().port();
        giong::spawn(async move {
            giong_http::Server::new()
                .serve_tls(tls, acceptor, authorization_and_version)
                .await
        });
        let token = Secret::new("TOKEN", b"Bearer t0ken".to_vec());
        let g = Grant::builder("http2")
            .connect(&format!("localhost:{plain_port}"))
            .connect(&format!("localhost:{tls_port}"))
            .secret(&token, &format!("localhost:{plain_port}"))
            .secret(&token, &format!("localhost:{tls_port}"))
            .build()
            .unwrap();
        g.scope(|| async {
            let secret = grant::secret("TOKEN")?;
            let h2c = Client::builder().http2_prior_knowledge(true).build();
            let r = h2c
                .get(&format!("http://localhost:{plain_port}/"))
                .header_secret("Authorization", secret.clone())
                .send()
                .await
                .unwrap();
            assert_eq!(r.text().unwrap(), "Bearer t0ken HTTP/2");
            let https = Client::builder()
                .tls(TlsConnector::with_root_pem(cert.as_bytes()).unwrap())
                .build();
            for _ in 0..2 {
                let r = https
                    .get(&format!("https://localhost:{tls_port}/"))
                    .header_secret("Authorization", secret.clone())
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.text().unwrap(), "Bearer t0ken HTTP/2");
            }
            // The same server under another of its names: the request
            // and the TLS name say other.test, not the bound host.
            let e = https
                .get(&format!("https://localhost:{tls_port}/"))
                .header("Host", "other.test")
                .header_secret("Authorization", secret.clone())
                .send()
                .await
                .unwrap_err();
            assert!(e.to_string().contains("other.test"), "{e}");
            Ok::<_, io::Error>(())
        })
        .await
        .unwrap();
    });
}

/// Connections to an origin the grant does not allow, opened by other work
/// with the same client, do not carry the requests of the granted work.
#[test]
fn a_kept_connection_is_not_a_way_around_the_grant() {
    giong::block_on(async {
        let served = std::rc::Rc::new(std::cell::Cell::new(0));
        let serve = |count: bool| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let served = served.clone();
            let answer = move |req: giong_http::Request| {
                if count {
                    served.set(served.get() + 1);
                }
                // `/to/PORT`: a redirect there.
                let to = req.path().strip_prefix("/to/").map(str::to_owned);
                async move {
                    match to {
                        Some(port) => giong_http::Response::new(302)
                            .header("location", format!("http://127.0.0.1:{port}/")),
                        None => giong_http::Response::text("served"),
                    }
                }
            };
            giong::spawn(async move { giong_http::Server::new().serve(listener, answer).await });
            port
        };
        let (allowed, other) = (serve(false), serve(true));
        for h2 in [false, true] {
            let client = Client::builder().http2_prior_knowledge(h2).build();
            let url = format!("http://127.0.0.1:{other}/");
            // Work outside the grant leaves an idle connection behind.
            assert!(client.get(&url).send().await.unwrap().is_success());
            assert_eq!(client.connections(&url), (1, 1), "http2: {h2}");
            let before = served.get();
            let g = Grant::builder("one server")
                .connect(&format!("127.0.0.1:{allowed}"))
                .build()
                .unwrap();
            g.scope(|| async {
                let good = format!("http://127.0.0.1:{allowed}");
                assert!(client.get(&good).send().await.unwrap().is_success());
                let refused = |e: giong_http::client::Error| {
                    assert_eq!(source_code(&e), Some(Code::GrantDenied), "{e}");
                    assert_eq!(e.kind(), ErrorKind::Connect, "{e}");
                };
                refused(client.get(&url).send().await.unwrap_err());
                refused(client.post(&url).body("x").send().await.unwrap_err());
                let (request, _body) = client.post(&url).streamed_body();
                refused(request.send().await.unwrap_err());
                refused(
                    client
                        .get(&url)
                        .send_streaming()
                        .await
                        .map(drop)
                        .unwrap_err(),
                );
                // A server the grant allows sends the client there.
                let moved = format!("{good}/to/{other}");
                let e = client.get(&moved).send().await.unwrap_err();
                let said = e.to_string();
                refused(e);
                // It names the one whose answer to look at, and has the words of
                // the refusal once.
                let start = format!(
                    "GIONG-E0053: cannot connect to http://127.0.0.1:{other} (redirected there \
                     by {moved}): grant \"one server\" refused to "
                );
                assert!(said.starts_with(&start), "{said}");
                for once in ["E0053: ", ". See https://"] {
                    assert_eq!(said.matches(once).count(), 1, "{said}");
                }
                refused(client.preconnect(&url).await.unwrap_err());
                let within = std::time::Duration::from_secs(30);
                refused(client.ping_idle_http2(&url, within).await.unwrap_err());
                Ok::<_, io::Error>(())
            })
            .await
            .unwrap();
            assert_eq!(served.get(), before, "http2: {h2}");
        }
    });
}

/// A server on 127.0.0.1 that answers each request with 200, and its port.
fn plain_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let ok = |_| async { giong_http::Response::text("served") };
    giong::spawn(async move { giong_http::Server::new().serve(listener, ok).await });
    port
}

async fn granted<T>(grant: GrantBuilder, work: impl std::future::Future<Output = T>) -> T {
    grant.build().unwrap().scope(|| work).await
}

fn assert_refused<T>(r: Result<T, giong_http::client::Error>) -> String {
    let e = r.map(drop).expect_err("the request was not refused");
    assert_eq!(source_code(&e), Some(Code::GrantDenied), "{e}");
    // Nothing that passes, for whoever asks the error whether to try again.
    assert!(!e.is_transient(), "{e}");
    assert_eq!(e.giong_code(), Code::GrantDenied);
    let said = e.to_string();
    assert!(is_refusal(&e), "{e}");
    let e = io::Error::from(e);
    assert!(is_refusal(&e), "{e}");
    assert_eq!(giong::error::code(&e), Some(Code::GrantDenied));
    said
}

/// A connection opened by work that was not under the grant does not know
/// where it goes, and cannot carry a secret: the request gets another one.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_secret_header_is_sent_by_a_client_that_was_used_before() {
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = authorization_and_version;
        giong::spawn(async move { giong_http::Server::new().serve(listener, app).await });
        let url = &format!("http://localhost:{port}/");
        let bound = &format!("localhost:{port}");
        let token = &Secret::new("TOKEN", b"t0ken".to_vec());
        for http2 in [false, true] {
            let client = &Client::builder().http2_prior_knowledge(http2).build();
            assert!(client.get(url).send().await.unwrap().is_success());
            let g = Grant::builder("a secret").connect(bound);
            granted(g.secret(token, bound), async {
                for _ in 0..2 {
                    let secret = grant::secret("TOKEN").unwrap();
                    let r = client.get(url).header_secret("Authorization", secret);
                    let r = r.send().await.unwrap();
                    assert!(r.text().unwrap().starts_with("t0ken"));
                }
            })
            .await;
            // Both are the client's, whoever asks.
            assert_eq!(client.connections(url), (2, 2));
            if http2 {
                let within = std::time::Duration::from_secs(10);
                assert_eq!(client.ping_idle_http2(url, within).await.unwrap(), 2);
            }
        }
    });
}

/// A library that looks a name up and then asks one of its addresses, as
/// `TcpStream::connect` takes them: the grant's own lookup returned it.
#[test]
fn an_address_the_grant_looked_up_can_be_asked() {
    giong::block_on(async {
        let port = plain_server();
        let g = Grant::builder("a name").connect(&format!("localhost:{port}"));
        granted(g, async {
            let client = Client::new();
            let url = format!("http://127.0.0.1:{port}/");
            assert_refused(client.get(&url).send().await);
            let found = giong::net::lookup_host(("localhost", port)).await.unwrap();
            assert!(found.iter().any(|a| a.is_ipv4()));
            assert!(client.get(&url).send().await.unwrap().is_success());
            // On the port the rule names, and at no other address.
            let other = format!("http://127.0.0.1:{}/", port ^ 1);
            assert_refused(client.get(&other).send().await);
            assert_refused(
                client
                    .get(&format!("http://127.0.0.2:{port}/"))
                    .send()
                    .await,
            );
        })
        .await;
    });
}

/// A granted name does not lead to a service of this machine, and neither
/// does a connection to that name which other work left in the pool.
#[test]
fn a_kept_connection_to_a_local_service_is_not_for_a_granted_name() {
    use giong_http::client::Proxy;
    giong::block_on(async {
        let port = plain_server();
        // A name that leads to 127.0.0.1 (RFC 6761), as one of an attacker's
        // may.
        let name = format!("app.localhost:{port}");
        let direct = |h2| Client::builder().http2_prior_knowledge(h2).build();
        let proxy = Proxy::all(&format!("http://{name}")).unwrap();
        let proxied = Client::builder().proxy(proxy).build();
        let origin = format!("http://{name}/");
        for (client, url, h2) in [
            (direct(false), &*origin, false),
            (direct(true), &*origin, true),
            (proxied, "http://service.test/", false),
        ] {
            assert!(client.get(url).send().await.unwrap().is_success());
            let kept = client.connections(url);
            assert_eq!(kept, (1, 1));
            let by_name = || {
                let g = Grant::builder("a name").connect("service.test:80");
                g.connect(&name)
            };
            granted(by_name(), async {
                assert_refused(Client::new().get(&origin).send().await);
                assert_refused(client.get(url).send().await);
                assert_refused(client.get(url).send_streaming().await);
                if h2 {
                    // As if it were not there.
                    let within = std::time::Duration::from_secs(30);
                    assert_eq!(client.ping_idle_http2(url, within).await.unwrap(), 0);
                }
                assert_refused(client.preconnect(url).await);
            })
            .await;
            // The refusal cost the connection nothing, and a rule for the
            // address allows it.
            assert_eq!(client.connections(url), kept);
            let by_address = by_name().connect(&format!("127.0.0.1:{port}"));
            granted(by_address, async {
                assert!(client.get(url).send().await.unwrap().is_success());
            })
            .await;
            assert_eq!(client.connections(url), kept);
        }
    });
}

/// A request has a connection opened that others wait for, and does so under
/// its own grant: that it is refused is its own error, and no other's, also
/// when it is not there any more to take it.
#[test]
fn a_refused_connection_is_refused_to_its_request_alone() {
    use std::future::{poll_fn, Future};
    use std::task::Poll;
    giong::block_on(async {
        // Leads to 127.0.0.1 (RFC 6761), which a rule for the name does not
        // give.
        let name = format!("app.localhost:{}", plain_server());
        let url = format!("http://{name}/");
        for given_up in [false, true] {
            let client = Client::builder().http2_prior_knowledge(true).build();
            let refused = granted(Grant::builder("a name").connect(&name), async {
                assert_refused(client.get(&url).send().await)
            });
            let mut refused = Box::pin(refused);
            let mut other = Box::pin(client.get(&url).send());
            let pending = poll_fn(|cx| {
                let refused = refused.as_mut().poll(cx).is_pending();
                Poll::Ready(refused && other.as_mut().poll(cx).is_pending())
            });
            assert!(pending.await);
            if !given_up {
                refused.await;
            } else {
                drop(refused);
            }
            let other = giong::time::timeout(std::time::Duration::from_secs(30), other).await;
            assert!(other.expect("still waits").unwrap().is_success());
        }
    });
}

/// A request through a proxy reaches the host it names, which the proxy
/// connects to for it: the grant has to allow that host, and the proxy, for
/// a kept connection as for a new one.
#[test]
fn a_request_through_a_proxy_needs_the_proxy_and_the_origin() {
    use giong_http::client::Proxy;
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let reached = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = reached.clone();
        giong::spawn(async move {
            while let Ok(stream) = listener.accept().await {
                count.set(count.get() + 1);
                giong::spawn(echo_authorization(stream));
            }
        });
        let proxy = || Proxy::all(&format!("http://127.0.0.1:{port}")).unwrap();
        let client = Client::builder().proxy(proxy()).build();
        let url = "http://service.test/";
        assert!(client.get(url).send().await.unwrap().is_success());
        let host = |g: GrantBuilder| g.connect("service.test:80");
        let through = |g: GrantBuilder| g.connect(&format!("127.0.0.1:{port}"));
        let none = || Grant::builder("proxied");
        for (g, works) in [
            (none(), false),
            (host(none()), false),
            (through(none()), false),
            (through(host(none())), true),
        ] {
            granted(g, async {
                let sent = client.get(url).send().await;
                if works {
                    assert!(sent.unwrap().is_success());
                } else {
                    assert_refused(sent);
                }
            })
            .await;
        }
        // Another host, by every way out: the proxy hears nothing of it.
        assert_eq!(reached.get(), 1);
        granted(through(host(none())), async {
            let client = Client::builder().proxy(proxy()).build();
            for url in [
                "http://evil.test/",
                "https://evil.test/",
                "http://10.0.0.1/",
            ] {
                let said = assert_refused(client.get(url).send().await);
                assert!(said.contains("connect to http"), "{said}");
            }
            assert_refused(client.preconnect("https://evil.test/").await);
            #[cfg(feature = "websocket")]
            assert_refused(client.websocket("ws://evil.test/").connect().await);
        })
        .await;
        assert_eq!(reached.get(), 1);
    });
}

/// A granted name leads into a private network only if its rule says so, as
/// the host of a request, where a redirect leads, and as the proxy.
#[cfg(target_os = "linux")]
#[test]
fn a_name_leads_into_a_private_network_only_if_its_rule_says_so() {
    use giong_http::client::Proxy;

    let hosts = format!(
        "{} db.internal\n169.254.169.254 meta.internal\n",
        inside::ADDRESS
    );
    if !inside::inside(
        "a_name_leads_into_a_private_network_only_if_its_rule_says_so",
        &hosts,
    ) {
        return;
    }
    giong::block_on(async {
        // The server inside, which is a proxy as well: it answers for any host.
        let listener = TcpListener::bind((inside::ADDRESS, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let reached = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = reached.clone();
        giong::spawn(async move {
            while let Ok(stream) = listener.accept().await {
                count.set(count.get() + 1);
                giong::spawn(echo_authorization(stream));
            }
        });
        // One outside: `/NAME` is a redirect to that name, on the same port.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let outside = listener.local_addr().unwrap();
        let answer = move |req: giong_http::Request| {
            let to = format!("http://{}:{port}/", &req.path()[1..]);
            async move { giong_http::Response::new(302).header("location", to) }
        };
        giong::spawn(async move { giong_http::Server::new().serve(listener, answer).await });

        for name in ["db.internal", "meta.internal"] {
            let there = format!("{name}:{port}");
            let direct = Client::new();
            let proxy = Proxy::all(&format!("http://{there}")).unwrap();
            let through = Client::builder().proxy(proxy).build();
            for (client, url) in [
                (&direct, format!("http://{there}/")),
                (&direct, format!("http://{outside}/{name}")),
                (&through, "http://service.test/".to_owned()),
            ] {
                let others = || {
                    let g = Grant::builder("tenant").connect("service.test:80");
                    g.connect(&outside.to_string())
                };
                let before = reached.get();
                let said = granted(others().connect(&there), async {
                    assert_refused(client.get(&url).send().await)
                });
                let said = said.await;
                assert!(
                    said.contains(&format!("connect to {name}: it leads")),
                    "{said}"
                );
                assert_eq!(reached.get(), before, "{url}");
                let private = format!("connect_private {there}");
                let advised = said.contains(&format!("`{private}`"));
                assert_eq!(advised, name == "db.internal", "{said}");
                granted(others().rules(&private), async {
                    let sent = client.get(&url).send().await;
                    if name == "db.internal" {
                        assert!(sent.unwrap().is_success(), "{url}");
                    } else {
                        let said = assert_refused(sent);
                        assert!(said.contains("forged request"), "{said}");
                    }
                })
                .await;
            }
        }
        // The redirect led to a connection that was there.
        assert_eq!(reached.get(), 2);
    });
}

/// A name with an address inside and an ordinary one: what a grant for the
/// name gives is the second, whichever of them other work has a connection
/// to. That one is not used, nor is it a refusal; it stays for the others.
#[cfg(target_os = "linux")]
#[test]
fn a_kept_connection_to_another_address_of_a_name_is_no_refusal() {
    let hosts = format!(
        "{} db.internal\n{} db.internal\n",
        inside::ADDRESS,
        inside::ORDINARY
    );
    let test = "a_kept_connection_to_another_address_of_a_name_is_no_refusal";
    if !inside::inside(test, &hosts) {
        return;
    }
    let serve = |address, port, says: &'static str| {
        let listener = TcpListener::bind((address, port)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let answer = move |_| async move { giong_http::Response::text(says) };
        giong::spawn(async move { giong_http::Server::new().serve(listener, answer).await });
        port
    };
    let within = std::time::Duration::from_secs(30);
    giong::block_on(async {
        for h2 in [false, true] {
            // Only the server inside is there for the service's own request.
            let port = serve(inside::ADDRESS, 0, "inside");
            let client = Client::builder()
                .http2_prior_knowledge(h2)
                .max_connections_per_host(1)
                .build();
            let url = format!("http://db.internal:{port}/");
            let ask = || {
                let sent = client.get(&url).send();
                async move { sent.await.map(|r| r.text().unwrap().to_owned()) }
            };
            assert_eq!(ask().await.unwrap(), "inside");
            serve(inside::ORDINARY, port, "outside");
            let tenant = Grant::builder("tenant").connect(&format!("db.internal:{port}"));
            let tenant = tenant.build().unwrap();
            let work = || async {
                if h2 {
                    assert_eq!(client.ping_idle_http2(&url, within).await.unwrap(), 0);
                }
                client.preconnect(&url).await.unwrap();
                assert_eq!(client.connections(&url), (2, 2));
                if h2 {
                    assert_eq!(client.ping_idle_http2(&url, within).await.unwrap(), 1);
                }
                for _ in 0..3 {
                    assert_eq!(ask().await.unwrap(), "outside");
                }
                let all = [ask(), ask(), ask()].map(giong::spawn);
                for one in all {
                    assert_eq!(one.await.unwrap().unwrap(), "outside");
                }
                Ok::<_, io::Error>(())
            };
            tenant.scope(work).await.unwrap();
            // The address that the one lookup left out, and nothing else.
            assert_refusals(&tenant, 1);
            assert_eq!(ask().await.unwrap(), "inside");
            assert_eq!(client.connections(&url), (2, 2));
        }
    });
}

/// Requests wait in line for room on the one HTTP/2 connection there may be.
/// The first there may not use it once there is some: the next one does.
#[cfg(target_os = "linux")]
#[test]
fn room_on_a_connection_that_a_request_may_not_use_goes_to_the_next() {
    let hosts = format!("{} db.internal\n", inside::ADDRESS);
    let test = "room_on_a_connection_that_a_request_may_not_use_goes_to_the_next";
    if !inside::inside(test, &hosts) {
        return;
    }
    let a_while = std::time::Duration::from_millis(200);
    giong::block_on(async {
        let listener = TcpListener::bind((inside::ADDRESS, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let slow = move |_| async move {
            giong::time::sleep(a_while).await;
            giong_http::Response::new(200)
        };
        let server = giong_http::Server::new().max_concurrent_streams(1);
        giong::spawn(async move { server.serve(listener, slow).await });
        let client = Client::builder()
            .http2_prior_knowledge(true)
            .max_connections_per_host(1)
            .build();
        let url = format!("http://db.internal:{port}/");
        let ask = || {
            let sent = client.get(&url).send();
            giong::spawn(async move { sent.await.map(|r| r.is_success()) })
        };
        // The connection is there, and knows how many streams it may have.
        assert!(ask().await.unwrap().unwrap());
        let takes_the_room = ask();
        giong::yield_now().await;
        let tenant = Grant::builder("tenant").connect(&format!("db.internal:{port}"));
        let tenant = tenant.build().unwrap();
        let first = tenant.scope(|| std::future::ready(ask())).await;
        giong::yield_now().await;
        let next = ask();
        assert!(takes_the_room.await.unwrap().unwrap());
        assert_refused(first.await.unwrap());
        let next = giong::time::timeout(a_while * 50, next).await;
        assert!(next.expect("nobody told it of the room").unwrap().unwrap());
    });
}

/// Requests that may share an HTTP/2 connection wait for one to be opened. One
/// under a grant opens it to the addresses alone that this gives: where nothing
/// answers there, those who may go elsewhere do not wait for it.
#[cfg(target_os = "linux")]
#[test]
fn a_connection_to_some_of_the_addresses_holds_up_no_one_who_may_go_to_all() {
    let hosts = format!(
        "{} db.internal\n{} db.internal\n",
        inside::ORDINARY,
        inside::ADDRESS
    );
    let test = "a_connection_to_some_of_the_addresses_holds_up_no_one_who_may_go_to_all";
    if !inside::inside(test, &hosts) {
        return;
    }
    let connect_timeout = std::time::Duration::from_secs(20);
    giong::block_on(async {
        let listener = TcpListener::bind((inside::ADDRESS, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let answer = |_| async { giong_http::Response::text("inside") };
        giong::spawn(async move { giong_http::Server::new().serve(listener, answer).await });
        // Listens, and has no room for a connection.
        let full = silent(&format!("{}:{port}", inside::ORDINARY));
        let client = Client::builder()
            .http2_prior_knowledge(true)
            .connect_timeout(connect_timeout)
            .build();
        let url = format!("http://db.internal:{port}/");
        let ask = || {
            let sent = client.get(&url).send();
            giong::spawn(async move { sent.await.map(|r| r.text().unwrap().to_owned()) })
        };
        let tenant = Grant::builder("tenant").connect(&format!("db.internal:{port}"));
        let tenant = tenant.build().unwrap();
        let started = std::time::Instant::now();
        // The tenant's come first, and one more once it connects.
        let held = tenant
            .scope(|| std::future::ready([ask(), ask(), ask()]))
            .await;
        let waits = ask();
        giong::time::sleep(std::time::Duration::from_millis(100)).await;
        let late = tenant.scope(|| std::future::ready(ask())).await;
        let late_too = ask();
        for one in [waits, late_too, ask()] {
            assert_eq!(one.await.unwrap().unwrap(), "inside");
        }
        assert!(started.elapsed() < connect_timeout / 2);
        // The tenant's still share theirs: one, and another in a pool of their
        // own since there is a connection that is not for them.
        assert_refusals(&tenant, 2);
        for one in held.into_iter().chain([late]) {
            assert!(!one.is_finished());
            one.abort();
        }
        drop(full);
    });
}

/// A connection for the requests under one grant ends with the last of them,
/// and leaves its place to the others.
#[cfg(target_os = "linux")]
#[test]
fn a_connection_for_one_grant_ends_with_its_requests() {
    let hosts = format!(
        "{} db.internal\n{} db.internal\n",
        inside::ORDINARY,
        inside::ADDRESS
    );
    if !inside::inside("a_connection_for_one_grant_ends_with_its_requests", &hosts) {
        return;
    }
    let connect_timeout = std::time::Duration::from_secs(20);
    giong::block_on(async {
        let listener = TcpListener::bind((inside::ADDRESS, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let answer = |_| async { giong_http::Response::text("inside") };
        giong::spawn(async move { giong_http::Server::new().serve(listener, answer).await });
        let _full = silent(&format!("{}:{port}", inside::ORDINARY));
        let client = Client::builder()
            .http2_prior_knowledge(true)
            .max_connections_per_host(1)
            .connect_timeout(connect_timeout)
            .build();
        let url = format!("http://db.internal:{port}/");
        let tenant = Grant::builder("tenant").connect(&format!("db.internal:{port}"));
        let tenant = tenant.build().unwrap();
        let started = std::time::Instant::now();
        let given_up = client.get(&url).timeout(connect_timeout / 40).send();
        let given_up = tenant
            .scope(|| std::future::ready(giong::spawn(given_up)))
            .await;
        giong::time::sleep(connect_timeout / 100).await;
        // There is one place, which the tenant's connection has.
        let waits = client.get(&url).send();
        assert_eq!(waits.await.unwrap().text().unwrap(), "inside");
        assert!(started.elapsed() < connect_timeout / 2);
        let given_up = given_up.await.unwrap().unwrap_err();
        assert_eq!(given_up.kind(), ErrorKind::Timeout, "{given_up}");
    });
}

/// A request that was polled outside a grant first and is awaited in it has the
/// connection of the work in that grant opened, once, and its error.
#[cfg(target_os = "linux")]
#[test]
fn a_request_taken_into_a_grant_has_the_error_of_its_connection() {
    use std::future::Future;
    use std::task::{Context, Waker};
    let hosts = format!(
        "{} db.internal\n{} db.internal\n",
        inside::ORDINARY,
        inside::ADDRESS
    );
    let test = "a_request_taken_into_a_grant_has_the_error_of_its_connection";
    if !inside::inside(test, &hosts) {
        return;
    }
    giong::block_on(async {
        // Nobody listens there.
        let url = "http://db.internal:9/";
        let client = Client::builder().http2_prior_knowledge(true);
        let client = client.timeout(std::time::Duration::from_secs(10)).build();
        let tenant = Grant::builder("tenant").connect("db.internal:9");
        let tenant = tenant.build().unwrap();
        let [mut first, mut second] = [(); 2].map(|()| Box::pin(client.get(url).send()));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        let error = tenant.scope(|| second).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Connect, "{error}");
        assert_refusals(&tenant, 1);
    });
}

/// A request whose time was up while no connection could be opened is told so,
/// also where its grant leaves out an address.
#[cfg(target_os = "linux")]
#[test]
fn a_request_in_line_under_a_grant_is_told_that_the_server_is_out_of_reach() {
    let hosts = format!(
        "{} db.internal\n{} db.internal\n",
        inside::ORDINARY,
        inside::ADDRESS
    );
    let test = "a_request_in_line_under_a_grant_is_told_that_the_server_is_out_of_reach";
    if !inside::inside(test, &hosts) {
        return;
    }
    let connect_timeout = std::time::Duration::from_millis(400);
    giong::block_on(async {
        let _full = silent(&format!("{}:80", inside::ORDINARY));
        let client = Client::builder()
            .http2_prior_knowledge(true)
            .connect_timeout(connect_timeout)
            .timeout(connect_timeout * 5 / 2)
            .build();
        let ask = || giong::spawn(client.get("http://db.internal/").send());
        let tenant = Grant::builder("tenant").connect("db.internal:80");
        let tenant = tenant.build().unwrap();
        let asked = [(); 8].map(|()| tenant.scope(|| std::future::ready(ask())));
        let mut in_line = 0;
        for one in asked.map(|asked| giong::spawn(asked)) {
            let error = one.await.unwrap().await.unwrap().unwrap_err();
            if error.kind() == ErrorKind::Timeout {
                in_line += 1;
                let text = error.to_string();
                assert!(
                    text.contains("the last attempt to open one failed"),
                    "{text}"
                );
            }
        }
        // One attempt after the other, each with an error for one request.
        assert!(in_line > 0);
    });
}

/// A listener at `at` whose queue is full: a connect there hangs. And what
/// fills it.
#[cfg(target_os = "linux")]
fn silent(at: &str) -> (socket2::Socket, Vec<std::net::TcpStream>) {
    let at: std::net::SocketAddr = at.parse().unwrap();
    let listener = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None);
    let listener = listener.unwrap();
    listener.bind(&at.into()).unwrap();
    listener.listen(0).unwrap();
    let mut queue = Vec::new();
    let a_moment = std::time::Duration::from_millis(300);
    while let Ok(stream) = std::net::TcpStream::connect_timeout(&at, a_moment) {
        queue.push(stream);
        assert!(queue.len() < 10, "the queue has no end");
    }
    (listener, queue)
}

/// A secret bound to the host a proxy runs on does not go to the proxy in a
/// request for another host, nor through a tunnel of it to another port.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_secret_header_does_not_go_through_a_proxy() {
    use giong_http::client::Proxy;
    giong::block_on(async {
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        proxy.set_nonblocking(true).unwrap();
        let bound = format!("localhost:{}", proxy.local_addr().unwrap().port());
        let token = Secret::new("TOKEN", b"t0ken".to_vec());
        let client = Client::builder()
            .proxy(Proxy::all(&format!("http://{bound}")).unwrap())
            .timeout(std::time::Duration::from_secs(5))
            .build();
        let hosts = Grant::builder("proxied").connect("other.test:80");
        let hosts = hosts.connect("localhost:1").connect(&bound);
        let hosts = hosts.secret(&token, &bound).build().unwrap();
        let work = async {
            let secret = || grant::secret("TOKEN").unwrap();
            for (url, host) in [
                ("http://other.test/", Some(&bound)),
                ("https://localhost:1/", None),
                ("http://other.test/", None),
            ] {
                let mut request = client.get(url).header_secret("Authorization", secret());
                if let Some(host) = host {
                    request = request.header("Host", host);
                }
                let e = request.send().await.unwrap_err();
                assert_eq!(source_code(&e), Some(Code::SecretDenied), "{e}");
                // The advice is not to give it to the proxy.
                assert!(!e.to_string().contains(".secret("), "{e}");
                let e = proxy.accept().expect_err("the proxy was asked");
                assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
            }
        };
        hosts.scope(|| work).await;
        assert_refusals(&hosts, 3);
    });
}

/// Requests that began under a grant with a secret, and went on under one
/// without, leave no connection that cannot say where it goes among those that
/// are kept for requests with one.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_request_taken_out_of_its_scope_leaves_the_pool_for_secrets_alone() {
    use std::future::Future;
    use std::task::{Context, Waker};
    giong::block_on(async {
        let bound = &format!("localhost:{}", plain_server());
        let url = &format!("http://{bound}/");
        for h2 in [false, true] {
            let client = &Client::builder().http2_prior_knowledge(h2).build();
            granted(Grant::builder("other").connect(bound), async {
                let mine = Secret::new("MINE", b"x".to_vec());
                let own = Grant::builder("own").connect(bound).secret(&mine, bound);
                let [mut first, mut second] = [(); 2].map(|()| Box::pin(client.get(url).send()));
                granted(own, async {
                    let mut cx = Context::from_waker(Waker::noop());
                    assert!(first.as_mut().poll(&mut cx).is_pending());
                    assert!(second.as_mut().poll(&mut cx).is_pending());
                })
                .await;
                // Over HTTP/2 the second waits for the connection of the
                // first, and opens its own when that is given up.
                drop(first);
                assert!(second.await.unwrap().is_success());
            })
            .await;
            let token = Secret::new("TOKEN", b"t0ken".to_vec());
            let grant = Grant::builder("token").connect(bound).secret(&token, bound);
            granted(grant, async {
                let secret = grant::secret("TOKEN").unwrap();
                let request = client.get(url).header_secret("Authorization", secret);
                assert!(request.send().await.unwrap().is_success());
            })
            .await;
        }
    });
}

/// What a handler gives the server to run on a connection that became a
/// WebSocket is the handler's work, with its grant; and so is what that code
/// brings with it, when it is dropped.
#[cfg(feature = "websocket")]
#[test]
fn an_upgraded_connection_has_the_grant_of_its_handler() {
    use giong_http::websocket::{self, Config};
    use std::sync::mpsc::{channel, Sender};

    /// Says, when it is dropped, whether the grant refused it to listen.
    struct Drops(Sender<(&'static str, Option<Code>)>);

    impl Drop for Drops {
        fn drop(&mut self) {
            let _ = self.0.send(("dropped", try_to_listen()));
        }
    }

    fn try_to_listen() -> Option<Code> {
        let e = TcpListener::bind("127.0.0.1:0").err()?;
        giong::error::code(&e)
    }

    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, said) = channel();
        let handler = move |req: giong_http::Request| {
            let tx = tx.clone();
            async move {
                let drops = Drops(tx.clone());
                let work = async {
                    websocket::upgrade(&req, &Config::new(), move |ws| {
                        let _ = tx.send(("called", try_to_listen()));
                        async move {
                            let _drops = drops;
                            let _ = tx.send(("polled", try_to_listen()));
                            drop(ws);
                        }
                    })
                };
                let response = granted(Grant::builder("nothing"), work).await;
                match req.path() {
                    "/unused" => giong_http::Response::text("no"),
                    _ => response,
                }
            }
        };
        giong::spawn(async move { giong_http::Server::new().serve(listener, handler).await });
        let client = Client::new();
        let connect = |path| client.websocket(&format!("ws://localhost:{port}{path}"));
        let refused = Some(Code::GrantDenied);
        let open = connect("/unused").connect().await;
        assert!(open.is_err());
        assert_eq!(said.try_iter().collect::<Vec<_>>(), [("dropped", refused)]);
        let open = connect("/").connect().await.unwrap();
        // Until the session is over.
        while let Ok(Some(_)) = open.recv().await {}
        let all = ["called", "polled", "dropped"].map(|what| (what, refused));
        assert_eq!(said.try_iter().collect::<Vec<_>>(), all);
    });
}

/// HTTP/3, whose connections the requests of an origin share from the
/// moment one of them starts to connect.
#[cfg(feature = "http3")]
mod http3 {
    use super::*;
    use giong_http::Version;
    use giong_quic::{ClientConfig, Endpoint, ServerConfig};
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    /// A certificate for the names and the address used here.
    fn certificate() -> rcgen::CertifiedKey {
        let names = ["localhost", "app.localhost", "127.0.0.1", "db.internal"];
        rcgen::generate_simple_self_signed(names.map(str::to_owned)).unwrap()
    }

    #[allow(deprecated)] // *ring* alone: a peer without post-quantum groups
    fn provider() -> Arc<rustls::crypto::CryptoProvider> {
        Arc::new(rustls::crypto::ring::default_provider())
    }

    /// An HTTP/3 server with `cert`: its port. Each response says that port,
    /// and `alt_svc` is its header of that name.
    fn serve(cert: &rcgen::CertifiedKey, alt_svc: impl Fn() -> String + 'static) -> u16 {
        let endpoint = endpoint(cert, "127.0.0.1:0");
        let port = endpoint.local_addr().unwrap().port();
        let app = move |_| {
            let response = giong_http::Response::text(format!("HTTP/3 on {port}"));
            let response = response.header("alt-svc", alt_svc());
            async move { response }
        };
        giong::spawn(async move { giong_http::Server::new().serve_h3(endpoint, app).await });
        port
    }

    fn endpoint(cert: &rcgen::CertifiedKey, at: &str) -> Endpoint {
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
        let mut tls = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key.into())
            .unwrap();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let config = ServerConfig::new(tls).unwrap();
        Endpoint::server(at.parse().unwrap(), config).unwrap()
    }

    /// How a client that trusts `cert` speaks QUIC.
    fn quic(cert: &rcgen::CertifiedKey) -> ClientConfig {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        let mut tls = rustls::ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        ClientConfig::new(tls).unwrap()
    }

    fn client(quic: ClientConfig) -> Client {
        Client::builder()
            .http3_prior_knowledge(quic)
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(30))
            .build()
    }

    /// A client with prior knowledge of HTTP/3, and two servers it trusts
    /// under the names `localhost` and `app.localhost`: their ports.
    fn client_and_servers() -> (Client, u16, u16) {
        let cert = certificate();
        let serve = || serve(&cert, || "clear".to_owned());
        (client(quic(&cert)), serve(), serve())
    }

    /// As over TCP: a granted name does not lead to a service of this
    /// machine over a connection that was there.
    #[test]
    fn a_kept_connection_to_a_local_service_is_not_for_a_granted_name() {
        giong::block_on(async {
            let (client, port, _) = client_and_servers();
            let url = format!("https://app.localhost:{port}/");
            assert!(client.get(&url).send().await.unwrap().is_success());
            let by_name = || Grant::builder("a name").connect(&format!("app.localhost:{port}"));
            granted(by_name(), async {
                assert_refused(client.get(&url).send().await);
            })
            .await;
            let by_address = by_name().connect(&format!("127.0.0.1:{port}"));
            granted(by_address, async {
                assert!(client.get(&url).send().await.unwrap().is_success());
            })
            .await;
        });
    }

    /// Nor over a new one, which the client opens under its own grants, here
    /// none.
    #[test]
    fn a_new_connection_to_a_local_service_is_not_for_a_granted_name() {
        giong::block_on(async {
            let (client, port, _) = client_and_servers();
            let url = format!("https://app.localhost:{port}/");
            let by_name = Grant::builder("a name").connect(&format!("app.localhost:{port}"));
            granted(by_name, async {
                assert_refused(client.get(&url).send().await);
            })
            .await;
            assert!(client.get(&url).send().await.unwrap().is_success());
        });
    }

    /// A connection that is there is used after any number of lookups of
    /// other names, although each of its datagrams is checked by its address
    /// and a grant remembers so many of those.
    #[test]
    fn an_idle_connection_outlives_the_lookups_of_other_names() {
        use giong::net::{Resolver, ResolverConfig};
        giong::block_on(async {
            let cert = certificate();
            let port = serve(&cert, || "clear".to_owned());
            let others = 2100;
            let name = |i| format!("n{i}.many.example");
            let line = |i| format!("198.18.{}.{} {}\n", i / 256, i % 256, name(i));
            let hosts: String = (0..others).map(line).collect();
            let resolver = Resolver::new(ResolverConfig::parse("", &hosts));
            let g = Grant::builder("many names").connect(&format!("localhost:{port}"));
            granted(g.connect("*.many.example:443"), async {
                let client = Client::builder()
                    .http3_prior_knowledge(quic(&cert))
                    // Less than the idle timeout of a connection, 30 s: after
                    // that the client opens another.
                    .timeout(Duration::from_secs(20))
                    .build();
                let url = format!("https://localhost:{port}/");
                assert!(client.get(&url).send().await.unwrap().is_success());
                for i in 0..others {
                    resolver.lookup_ip(&name(i)).await.unwrap();
                }
                assert!(client.get(&url).send().await.unwrap().is_success());
            })
            .await;
        });
    }

    /// Nor does the request that had the connection opened find it forgotten,
    /// when it is polled again long after.
    #[test]
    fn the_request_that_opens_a_connection_outlives_the_lookups_of_other_names() {
        use giong::net::{Resolver, ResolverConfig};
        use std::future::{poll_fn, Future};
        use std::task::Poll;
        giong::block_on(async {
            let cert = certificate();
            let port = serve(&cert, || "clear".to_owned());
            let others = 2100;
            let name = |i| format!("n{i}.many.example");
            let line = |i| format!("198.18.{}.{} {}\n", i / 256, i % 256, name(i));
            let hosts: String = (0..others).map(line).collect();
            let resolver = Resolver::new(ResolverConfig::parse("", &hosts));
            let g = Grant::builder("many names").connect(&format!("localhost:{port}"));
            granted(g.connect("*.many.example:443"), async {
                let client = Client::builder()
                    .http3_prior_knowledge(quic(&cert))
                    // The first request's time has all the lookups in it.
                    .timeout(Duration::from_secs(120))
                    .build();
                let url = format!("https://localhost:{port}/");
                let mut first = Box::pin(client.get(&url).send());
                let begins = poll_fn(|cx| Poll::Ready(first.as_mut().poll(cx).is_pending()));
                assert!(begins.await);
                // It is open once another request has gone over it.
                assert!(client.get(&url).send().await.unwrap().is_success());
                for i in 0..others {
                    resolver.lookup_ip(&name(i)).await.unwrap();
                }
                assert!(first.await.unwrap().is_success());
            })
            .await;
        });
    }

    /// The client's QUIC endpoint sends for everybody who uses the client:
    /// the first of them does not leave its grant there.
    #[test]
    fn the_endpoint_does_not_keep_the_grant_of_its_first_user() {
        giong::block_on(async {
            let (client, first, second) = client_and_servers();
            let g = Grant::builder("one server").connect(&format!("localhost:{first}"));
            granted(g, async {
                let sent = client.get(&format!("https://localhost:{first}/")).send();
                assert!(sent.await.unwrap().is_success());
                let other = client.get(&format!("https://localhost:{second}/")).send();
                assert_refused(other.await);
            })
            .await;
            let other = client.get(&format!("https://localhost:{second}/")).send();
            assert!(other.await.unwrap().is_success());
        });
    }

    /// And the other way round: a client made under a grant asks what that
    /// grant allows also for work that is not under it, by name too.
    #[test]
    fn a_client_made_under_a_grant_works_outside_it() {
        giong::block_on(async {
            let (_, first, second) = client_and_servers();
            let cert = certificate();
            let port = serve(&cert, || "clear".to_owned());
            let quic = quic(&cert);
            let g = Grant::builder("one server").connect(&format!("localhost:{port}"));
            let client = granted(g, async { client(quic) }).await;
            let sent = client.get(&format!("https://localhost:{port}/")).send();
            assert!(sent.await.unwrap().is_success());
            // What it does not allow is refused, not tried until a timeout.
            for other in [first, second] {
                let sent = client.get(&format!("https://localhost:{other}/")).send();
                assert_refused(sent.await);
            }
        });
    }

    /// What says that HTTP/3 is on `port`.
    fn at(port: u16) -> String {
        format!("h3=\":{port}\"; ma=60")
    }

    /// A server over TCP that says its HTTP/3 is on `h3`: its port, which is
    /// another, as a rule for one is for TCP and UDP, and a client that goes
    /// there.
    fn serve_tcp(cert: &rcgen::CertifiedKey, h3: u16) -> (u16, Client) {
        serve_tcp_at(cert, "127.0.0.1:0", h3)
    }

    fn serve_tcp_at(cert: &rcgen::CertifiedKey, on: &str, h3: u16) -> (u16, Client) {
        use giong_tls::{Certificates, TlsAcceptor, TlsConnector};

        let (pem, key) = (cert.cert.pem(), cert.key_pair.serialize_pem());
        let certificates = Certificates::from_pem(pem.as_bytes(), key.as_bytes()).unwrap();
        let acceptor = TlsAcceptor::with_certificates(&certificates).unwrap();
        let port = |listener: &TcpListener| listener.local_addr().unwrap().port();
        let mut listeners = std::iter::repeat_with(|| TcpListener::bind(on).unwrap());
        let listener = listeners.find(|one| port(one) != h3).unwrap();
        let origin = port(&listener);
        let app = move |_| {
            let response = giong_http::Response::text("TCP");
            let response = response.header("alt-svc", at(h3));
            async move { response }
        };
        giong::spawn(async move {
            let server = giong_http::Server::new();
            server.serve_tls(listener, acceptor, app).await
        });
        let client = Client::builder()
            .tls(TlsConnector::with_root_pem(pem.as_bytes()).unwrap())
            .http3(quic(cert))
            .timeout(Duration::from_secs(30))
            .build();
        (origin, client)
    }

    /// Work that may ask an origin and not where its HTTP/3 is said to be has
    /// asked for nothing it may not: that goes over TCP, and is no refusal.
    #[test]
    fn an_alternative_that_is_not_granted_is_left_alone() {
        giong::block_on(async {
            let cert = certificate();
            let h3 = serve(&cert, || "clear".to_owned());
            let (origin, client) = serve_tcp(&cert, h3);
            let url = format!("https://127.0.0.1:{origin}/");
            let ask = || async {
                let response = client.get(&url).send().await.unwrap();
                response.text().unwrap().to_owned()
            };
            let g = Grant::builder("the origin").connect(&format!("127.0.0.1:{origin}"));
            let g = g.build().unwrap();
            let work = || async {
                for _ in 0..3 {
                    assert_eq!(ask().await, "TCP");
                }
                assert_eq!(client.preconnect(&url).await.unwrap(), Version::Http2);
                Ok::<_, io::Error>(())
            };
            g.scope(work).await.unwrap();
            // Others use it, also when it is there.
            assert_eq!(ask().await, format!("HTTP/3 on {h3}"));
            g.scope(work).await.unwrap();
            assert_refusals(&g, 0);
        });
    }

    /// A server that moves its HTTP/3 to another port is asked, on the
    /// connection that is there, only by work that may reach the port of
    /// that connection.
    #[test]
    fn a_connection_to_a_port_that_is_not_granted_is_not_used() {
        giong::block_on(async {
            let cert = certificate();
            let new = serve(&cert, move || "clear".to_owned());
            let old = serve(&cert, move || at(new));
            let (origin, client) = serve_tcp(&cert, old);
            for host in ["localhost", "127.0.0.1"] {
                let ask = || async {
                    let url = format!("https://{host}:{origin}/");
                    let response = client.get(&url).send().await.unwrap();
                    response.text().unwrap().to_owned()
                };
                let over_h3 = format!("HTTP/3 on {old}");
                // Work that is not under a grant learns of the old port, and
                // from there of the new one.
                assert_eq!(ask().await, "TCP");
                assert_eq!(ask().await, over_h3);
                let and = |port| {
                    let g = Grant::builder("two ports");
                    let g = g.connect(&format!("{host}:{origin}"));
                    g.connect(&format!("{host}:{port}"))
                };
                assert_eq!(granted(and(new), ask()).await, "TCP");
                assert_eq!(granted(and(old), ask()).await, over_h3);
            }
        });
    }

    /// HTTP/3 by hand on `endpoint`: 200, with `alt_svc` and the text "H3", to
    /// each request. Told to, it closes the connection of the next one instead.
    fn serve_by_hand(endpoint: Endpoint, alt_svc: &str) -> Rc<Cell<bool>> {
        // The status, and the field by its name in QPACK's static table.
        let mut fields = vec![0, 0, 0xd9, 0x5f, 0x44, alt_svc.len() as u8];
        fields.extend_from_slice(alt_svc.as_bytes());
        let mut answer = vec![0x01, fields.len() as u8];
        answer.append(&mut fields);
        answer.extend_from_slice(b"\x00\x02H3");
        let close = Rc::new(Cell::new(false));
        let told = close.clone();
        giong::spawn(async move {
            while let Some(conn) = endpoint.accept().await {
                let (told, answer) = (told.clone(), answer.clone());
                giong::spawn(async move {
                    let mut control = conn.open_uni().await.unwrap();
                    control.write_all(b"\x00\x04\x00").await.unwrap();
                    while let Ok((mut send, _recv)) = conn.accept_bi().await {
                        if told.take() {
                            return conn.close(0x100, b"");
                        }
                        send.write_all(&answer).await.unwrap();
                        send.finish().unwrap();
                    }
                });
            }
        });
        close
    }

    /// The server says that its HTTP/3 is on another port by now, which is not
    /// granted, and closes the connection to the old one under a request. That
    /// one goes over TCP, as the next would, and is no refusal.
    #[test]
    fn a_request_whose_alternative_moved_away_goes_over_tcp() {
        giong::block_on(async {
            let cert = certificate();
            let endpoint = endpoint(&cert, "127.0.0.1:0");
            let old = endpoint.local_addr().unwrap().port();
            let (origin, client) = serve_tcp(&cert, old);
            // A rule is for the port over TCP and over UDP.
            let mut servers = std::iter::repeat_with(|| serve(&cert, || "clear".to_owned()));
            let new = servers.find(|port| *port != origin).unwrap();
            let close = serve_by_hand(endpoint, &at(new));
            let url = format!("https://127.0.0.1:{origin}/");
            let ask = || async {
                let response = client.get(&url).send().await.unwrap();
                response.text().unwrap().to_owned()
            };
            assert_eq!(ask().await, "TCP");
            assert_eq!(ask().await, "H3");
            let g = Grant::builder("the old port").connect(&format!("127.0.0.1:{origin}"));
            let g = g.connect(&format!("127.0.0.1:{old}")).build().unwrap();
            let work = || async {
                assert_eq!(ask().await, "H3");
                close.set(true);
                assert_eq!(ask().await, "TCP");
                assert!(!close.get());
                Ok::<_, io::Error>(())
            };
            g.scope(work).await.unwrap();
            assert_refusals(&g, 0);
        });
    }

    /// A name with an address inside and an ordinary one, and a grant that
    /// gives the second.
    #[cfg(target_os = "linux")]
    mod two_addresses {
        use super::*;
        use std::time::Instant;

        fn inside(test: &str) -> bool {
            let hosts = format!(
                "{} db.internal\n{} db.internal\n",
                inside::ADDRESS,
                inside::ORDINARY
            );
            inside::inside(&format!("http3::two_addresses::{test}"), &hosts)
        }

        fn serve(cert: &rcgen::CertifiedKey, address: &str, port: u16, says: &'static str) -> u16 {
            let endpoint = endpoint(cert, &format!("{address}:{port}"));
            let port = endpoint.local_addr().unwrap().port();
            let app = move |_| async move { giong_http::Response::text(says) };
            giong::spawn(async move { giong_http::Server::new().serve_h3(endpoint, app).await });
            port
        }

        async fn ask(client: &Client, url: &str) -> String {
            let response = client.get(url).send().await.unwrap();
            assert_eq!(response.version(), Version::Http3);
            response.text().unwrap().to_owned()
        }

        /// Of the two, each has the connection it may use.
        #[test]
        fn a_kept_connection_to_the_other_is_no_refusal() {
            if !inside("a_kept_connection_to_the_other_is_no_refusal") {
                return;
            }
            giong::block_on(async {
                let cert = certificate();
                let port = serve(&cert, inside::ADDRESS, 0, "inside");
                let client = client(quic(&cert));
                let url = format!("https://db.internal:{port}/");
                assert_eq!(ask(&client, &url).await, "inside");
                serve(&cert, inside::ORDINARY, port, "outside");
                let tenant = Grant::builder("tenant").connect(&format!("db.internal:{port}"));
                let tenant = tenant.build().unwrap();
                let work = || async {
                    let all = [(); 4].map(|()| {
                        let (client, url) = (client.clone(), url.clone());
                        giong::spawn(async move { ask(&client, &url).await })
                    });
                    for one in all {
                        assert_eq!(one.await.unwrap(), "outside");
                    }
                    assert_eq!(client.preconnect(&url).await.unwrap(), Version::Http3);
                    Ok::<_, io::Error>(())
                };
                tenant.scope(work).await.unwrap();
                // They shared one, whose lookup left an address out.
                assert_refusals(&tenant, 1);
                assert_eq!(ask(&client, &url).await, "inside");
            });
        }

        /// Nothing answers at the address that the tenant may ask: that is
        /// no failure of a request that may ask the other, nor does it wait.
        #[test]
        fn a_failure_at_one_is_not_for_those_who_may_ask_both() {
            if !inside("a_failure_at_one_is_not_for_those_who_may_ask_both") {
                return;
            }
            giong::block_on(async {
                let cert = certificate();
                let port = serve(&cert, inside::ADDRESS, 0, "inside");
                let client = client(quic(&cert));
                let url = format!("https://db.internal:{port}/");
                let tenant = Grant::builder("tenant").connect(&format!("db.internal:{port}"));
                let asks = {
                    let (client, url) = (client.clone(), url.clone());
                    async move { ask(&client, &url).await }
                };
                let mut asks = std::pin::pin!(granted(tenant, asks));
                let some_time = Duration::from_millis(300);
                assert!(giong::time::timeout(some_time, asks.as_mut())
                    .await
                    .is_err());
                let started = Instant::now();
                assert_eq!(ask(&client, &url).await, "inside");
                // Far from the connect timeout, which the tenant waits for.
                assert!(started.elapsed() < Duration::from_secs(10));
                assert!(giong::time::timeout(some_time, asks).await.is_err());
            });
        }

        /// Where HTTP/3 is an offer, such a request goes over TCP, and the
        /// others go on using it.
        #[test]
        fn an_alternative_is_not_for_those_who_may_ask_one() {
            if !inside("an_alternative_is_not_for_those_who_may_ask_one") {
                return;
            }
            giong::block_on(async {
                let cert = certificate();
                let h3 = serve(&cert, inside::ADDRESS, 0, "inside");
                let (port, _) = serve_tcp_at(&cert, &format!("{}:0", inside::ADDRESS), h3);
                let (_, client) = serve_tcp_at(&cert, &format!("{}:{port}", inside::ORDINARY), h3);
                let url = format!("https://db.internal:{port}/");
                let over_tcp = || async {
                    let response = client.get(&url).send().await.unwrap();
                    assert_eq!(response.text().unwrap(), "TCP");
                };
                over_tcp().await;
                let and_h3 = || {
                    let g = Grant::builder("tenant").connect(&format!("db.internal:{port}"));
                    g.connect(&format!("db.internal:{h3}"))
                };
                // Before there is a connection, and once there is one.
                granted(and_h3(), over_tcp()).await;
                assert_eq!(ask(&client, &url).await, "inside");
                granted(and_h3(), over_tcp()).await;
                assert_eq!(ask(&client, &url).await, "inside");
            });
        }

        /// On a connection of others that goes to its own address it uses
        /// HTTP/3 too. The server closes that under its request: work that is
        /// not under a grant opens another, and the tenant goes over TCP.
        #[test]
        fn a_request_whose_alternative_closes_is_answered() {
            if !inside("a_request_whose_alternative_closes_is_answered") {
                return;
            }
            giong::block_on(async {
                let cert = certificate();
                let on = format!("{}:0", inside::ORDINARY);
                let endpoint = endpoint(&cert, &on);
                let h3 = endpoint.local_addr().unwrap().port();
                let close = serve_by_hand(endpoint, &at(h3));
                let (port, client) = serve_tcp_at(&cert, &on, h3);
                let url = format!("https://db.internal:{port}/");
                let ask = || async {
                    let response = client.get(&url).send().await.unwrap();
                    response.text().unwrap().to_owned()
                };
                assert_eq!(ask().await, "TCP");
                assert_eq!(ask().await, "H3");
                close.set(true);
                assert_eq!(ask().await, "H3");
                assert!(!close.get());
                let tenant = Grant::builder("tenant").connect(&format!("db.internal:{port}"));
                let tenant = tenant.connect(&format!("db.internal:{h3}"));
                granted(tenant, async {
                    assert_eq!(ask().await, "H3");
                    close.set(true);
                    assert_eq!(ask().await, "TCP");
                    assert!(!close.get());
                })
                .await;
            });
        }
    }
}
