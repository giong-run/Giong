//! Secret headers (`unstable-grants`): a capability grant's secret goes
//! only to the origin it is bound to.
#![cfg(feature = "unstable-grants")]

use std::io;

use giong::error::Code;
use giong::grant::{self, Grant, Secret};
use giong::net::{TcpListener, TcpStream};
use giong::task::Scope;
use giong_http::client::Client;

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
            .connect_net("127.0.0.1", Some(port))
            .secret(&token, &format!("localhost:{port}"))
            .build()
            .unwrap();
        Scope::new()
            .grant(g)
            .run(async {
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
                assert!(e.to_string().contains("other.test"), "{e}");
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
async fn authorization_and_version(req: giong_http::Request) -> giong_http::Response {
    let auth = req.header_str("authorization").unwrap_or("none").to_owned();
    giong_http::Response::text(format!("{auth} {}", req.version().as_str()))
}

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
        Scope::new()
            .grant(g)
            .run(async {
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

/// A request has a connection opened that others wait for, and does so under
/// its own grant: that it is refused is its own error, and no other's, also
/// when it is not there any more to take it.
#[test]
fn a_refused_connection_is_refused_to_its_request_alone() {
    use std::future::Future;
    use std::task::Poll;
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        giong::spawn(async move {
            giong_http::Server::new()
                .serve(listener, authorization_and_version)
                .await
        });
        let url = format!("http://127.0.0.1:{port}/");
        let nothing = Grant::builder("nothing").build().unwrap();
        for given_up in [false, true] {
            let client = Client::builder().http2_prior_knowledge(true).build();
            let (asks, to) = (client.clone(), url.clone());
            let refused = Scope::new().grant(nothing.clone());
            let mut refused = Box::pin(refused.run(async {
                let e = asks.get(&to).send().await.unwrap_err();
                assert_eq!(source_code(&e), Some(Code::GrantDenied), "{e}");
                Ok::<_, io::Error>(())
            }));
            let pending =
                std::future::poll_fn(|cx| Poll::Ready(refused.as_mut().poll(cx).is_pending()));
            assert!(pending.await);
            let mut other = Box::pin(client.get(&url).send());
            let pending =
                std::future::poll_fn(|cx| Poll::Ready(other.as_mut().poll(cx).is_pending()));
            assert!(pending.await);
            if !given_up {
                refused.await.unwrap();
            } else {
                drop(refused);
            }
            assert_eq!(other.await.unwrap().text().unwrap(), "none HTTP/2");
        }
    });
}
