//! HTTP requests as steps: the idempotency key, recording, replay without
//! sending, and a failed request that is tried again with the same key.
#![cfg(feature = "http")]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use giong::net::TcpListener;
use giong_durable::http::IDEMPOTENCY_KEY;
use giong_durable::{Code, Durable, MemoryJournal};
use giong_http::client::Client;
use giong_http::{Request, Response, Server};

/// A payments service that remembers each key it has seen, and answers a
/// repeated key with the first answer, as such services do.
fn payments(seen: Rc<RefCell<Vec<String>>>) -> String {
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
                    let key = req.header_str("idempotency-key").unwrap_or("").to_owned();
                    let mut seen = seen.borrow_mut();
                    let first = !seen.contains(&key);
                    seen.push(key.clone());
                    Response::text(format!(
                        "charged {} key={key} first={first}",
                        String::from_utf8_lossy(req.body())
                    ))
                    .header("X-Charge", "ch_1")
                }
            })
            .await
    });
    format!("http://{addr}")
}

#[test]
fn a_request_step_carries_its_key_and_replays_without_sending() {
    giong::block_on(async {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let base = payments(seen.clone());
        let client = Client::new();
        let d = Durable::new(MemoryJournal::default());
        let mut run = d.start(7, &100u64).await.unwrap();
        let key = run.key();
        let url = format!("{base}/charges");
        let r = run
            .http(&client, "POST", &url, |req| req.body("100"))
            .await
            .unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.header("x-charge"), Some("ch_1"));
        assert_eq!(
            String::from_utf8_lossy(&r.body),
            format!("charged 100 key={key} first=true")
        );
        assert_eq!(*seen.borrow(), vec![key.clone()]);
        // A crash before finish: recovery replays the response, sends nothing.
        drop(run);
        let mut runs = d.recover().await.unwrap();
        let mut run = runs.pop().unwrap();
        let again = run
            .http(&client, "POST", &url, |req| req.body("100"))
            .await
            .unwrap();
        assert_eq!(again, r);
        assert_eq!(seen.borrow().len(), 1, "replay sent nothing");
        run.finish(()).await.unwrap();
        let _ = IDEMPOTENCY_KEY;
    });
}

#[test]
fn a_request_that_gets_no_response_records_nothing_and_goes_again_with_its_key() {
    giong::block_on(async {
        // Nothing listens here: the first attempt fails before a response.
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
        let dead_url = format!(
            "http://{}/charges",
            dead.local_addr().unwrap().as_socket().unwrap()
        );
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .build();
        let d = Durable::new(MemoryJournal::default());
        let mut run = d.start(8, &1u64).await.unwrap();
        let key = run.key();
        let e = run
            .http(&client, "POST", &dead_url, |req| req)
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::DurableRequest);
        assert_eq!(run.key(), key, "the step was not used up");
        assert_eq!(d.journal().entries().len(), 1, "only the start");

        let seen = Rc::new(RefCell::new(Vec::new()));
        let base = payments(seen.clone());
        let r = run
            .http(&client, "POST", &format!("{base}/charges"), |req| req)
            .await
            .unwrap();
        assert!(r.is_success());
        assert_eq!(*seen.borrow(), vec![key]);
    });
}

#[test]
fn a_different_request_at_a_recorded_step_is_a_divergence() {
    giong::block_on(async {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let base = payments(seen.clone());
        let client = Client::new();
        let d = Durable::new(MemoryJournal::default());
        let mut run = d.start(9, &1u64).await.unwrap();
        run.http(&client, "POST", &format!("{base}/a"), |req| req)
            .await
            .unwrap();
        drop(run);
        let mut run = d.recover().await.unwrap().pop().unwrap();
        let e = run
            .http(&client, "POST", &format!("{base}/b"), |req| req)
            .await
            .unwrap_err();
        assert_eq!(e.code(), Code::DurableDivergence);
        assert_eq!(seen.borrow().len(), 1);
    });
}
