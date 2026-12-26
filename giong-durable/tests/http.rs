//! HTTP requests as steps: the idempotency key, recording, replay without
//! sending, and requests that get no response.
#![cfg(feature = "http")]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use giong::net::TcpListener;
use giong_durable::{Code, Durable, Failure, MemoryJournal, Retry, Run};
use giong_http::client::Client;
use giong_http::{Request, Response, Server};

type Seen = Rc<RefCell<Vec<String>>>;

/// A payments service that remembers each key it has seen, and answers a
/// repeated key as such. A body of `503x2` is answered 503 twice.
fn payments(seen: Seen) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    giong::spawn(async move {
        // No memory floor: the macOS runner's free and inactive memory once
        // fell under the default 256 MiB, and the server refused the test's
        // connection (GIONG-E1121). The sim tests' servers do the same.
        Server::new()
            .min_free_memory(0)
            .serve(listener, move |req: Request| {
                let seen = seen.clone();
                async move {
                    let keys = req
                        .headers()
                        .filter(|h| h.0.eq_ignore_ascii_case("idempotency-key"));
                    let keys: Vec<_> = keys.map(|h| String::from_utf8_lossy(h.1)).collect();
                    let key = keys.join(" and ");
                    let mut seen = seen.borrow_mut();
                    let first = !seen.contains(&key);
                    seen.push(key);
                    let body = String::from_utf8_lossy(req.body()).into_owned();
                    let status = match body.split_once('x') {
                        Some((s, times)) if seen.len() <= times.parse().unwrap() => {
                            s.parse().unwrap()
                        }
                        _ if body == "0" => 402,
                        _ => 200,
                    };
                    Response::new(status)
                        .body(format!("charged {body}, first={first}"))
                        .header("X-Charge", "ch_1")
                }
            })
            .await
    });
    format!("http://{addr}")
}

/// After a crash the recorded responses are returned and nothing is sent:
/// also when the service has another address by then.
#[test]
fn a_recorded_response_is_not_asked_for_again() {
    let journal = MemoryJournal::new();
    let seen: Seen = Rc::default();
    for crash in [true, false] {
        let (journal, sent) = (journal.clone(), seen.clone());
        giong::block_on(async move {
            let base = payments(sent.clone());
            let d = Durable::builder(journal)
                .workflow("pay", async move |run: &mut Run<MemoryJournal>, _: ()| {
                    let client = Client::new();
                    let url = format!("{base}/charges");
                    let r = run
                        .http("charge", &client, "POST", &url, |r| r.body("100"))
                        .await?;
                    assert!(r.is_success());
                    assert_eq!(r.header("x-charge"), Some("ch_1"));
                    // Sent as `X-Charge`.
                    let kept = ("x-charge".to_owned(), b"ch_1".to_vec());
                    assert!(r.headers.contains(&kept), "{:?}", r.headers);
                    // Refused, and still a response.
                    let no = run
                        .http("tip", &client, "POST", &url, |r| r.body("0"))
                        .await?;
                    assert_eq!((no.status, no.is_success()), (402, false));
                    if crash {
                        std::future::pending::<()>().await;
                    }
                    String::from_utf8(r.body).map_err(Failure::from)
                })
                .lease(Duration::from_millis(100))
                .open()
                .await
                .unwrap();
            if crash {
                d.start("pay", 1, &()).await.unwrap();
                while sent.borrow().len() < 2 {
                    giong::time::sleep(Duration::from_millis(5)).await;
                }
                giong::time::sleep(Duration::from_millis(50)).await;
            } else {
                assert_eq!(
                    d.call::<_, String>("pay", 1, &()).await.unwrap(),
                    "charged 100, first=true"
                );
            }
        });
    }
    let seen = seen.borrow();
    assert_eq!(seen.len(), 2, "the replay sent nothing: {seen:?}");
    assert_ne!(seen[0], seen[1], "each step has its own key");
}

/// A server that cannot answer now is asked again with the same key, and the
/// last it says is the step's result.
#[test]
fn a_server_that_is_busy_is_asked_again_with_the_same_key() {
    giong::block_on(async {
        let seen: Seen = Rc::default();
        let base = payments(seen.clone());
        let d = Durable::builder(MemoryJournal::new())
            .workflow(
                "pay",
                async move |run: &mut Run<MemoryJournal>, busy: String| {
                    let client = Client::new();
                    let own = busy == "503x1";
                    let build = |r: giong_http::client::RequestBuilder| {
                        let r = r.body(busy.clone());
                        if own {
                            r.header("idempotency-key", "my own")
                        } else {
                            r
                        }
                    };
                    let quick = Retry::new().first_wait(Duration::from_millis(1));
                    let sent = run.http_with("charge", quick, &client, "POST", &base, build);
                    Ok(sent.await?.status)
                },
            )
            .open()
            .await
            .unwrap();
        for (busy, status, times) in [
            ("503x2", 200, 3),
            ("429x4", 200, 5),
            ("504x9", 504, 5),
            ("503x1", 200, 2),
            ("501x1", 501, 1),
        ] {
            let got: u16 = d.call("pay", busy, &busy.to_owned()).await.unwrap();
            let keys = std::mem::take(&mut *seen.borrow_mut());
            assert_eq!((got, keys.len()), (status, times), "{busy}");
            assert!(keys.iter().all(|k| *k == keys[0]), "{busy}: {keys:?}");
            assert_eq!(keys[0] == "my own", busy == "503x1");
        }
    });
}

#[test]
fn a_request_without_a_response_is_sent_again_and_then_recorded_as_failed() {
    giong::block_on(async {
        // The port stays bound, without listening, for the whole test: a
        // port that was only closed went to the payments service of another
        // test of this run, which answered the request.
        let dead = {
            use socket2::{Domain, Socket, Type};
            let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            s.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
                .unwrap();
            s
        };
        let url = format!(
            "http://{}/charges?token=secret",
            dead.local_addr().unwrap().as_socket().unwrap()
        );
        let built = Rc::new(RefCell::new(0));
        let count = built.clone();
        let d = Durable::builder(MemoryJournal::new())
            .workflow(
                "w",
                async move |run: &mut Run<MemoryJournal>, url: String| {
                    let client = Client::new();
                    let build = |r: giong_http::client::RequestBuilder| {
                        *count.borrow_mut() += 1;
                        r
                    };
                    let quick = Retry::new().first_wait(Duration::from_millis(1));
                    let sent = run.http_with("get", quick, &client, "GET", &url, build);
                    let e = sent.await.unwrap_err();
                    assert_eq!(e.code(), Code::DurableRequest);
                    assert!(e.to_string().contains("after 5 attempts"), "{e}");
                    assert!(!e.to_string().contains("secret"), "{e}");
                    // A request that can never be sent is not tried again.
                    let e = run.http("ftp", &client, "GET", "ftp://x", |r| r).await;
                    let e = e.unwrap_err();
                    assert_eq!(e.code(), Code::DurableRequest);
                    assert!(!e.to_string().contains("attempts"), "{e}");
                    Ok(())
                },
            )
            .open()
            .await
            .unwrap();
        d.call::<_, ()>("w", 1, &url).await.unwrap();
        assert_eq!(*built.borrow(), 5);
    });
}
