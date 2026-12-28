//! Capability grants (`unstable-grants`): the password as a secret, revealed
//! only to the server it is bound to, and the grants a pool connects under.

use std::io;
use std::time::Duration;

use giong::error::Code;
use giong::grant::{self, Grant, Secret};
use giong_redis::{cmd, Client, Config, ErrorKind, Pool};

use crate::run;
use crate::server::APP;

#[test]
fn a_password_secret_goes_only_to_its_server() {
    run(|s| async move {
        let port = s.port;
        let password = Secret::new("REDIS", APP.1.as_bytes().to_vec());
        let g = Grant::builder("redis")
            .connect(&format!("localhost:{port}"))
            .connect(&format!("127.0.0.1:{port}"))
            .secret(&password, &format!("localhost:{port}"))
            .build()
            .unwrap();
        g.scope(|| async {
            let secret = grant::secret("REDIS")?;
            let config = |host: &str| {
                Config::new()
                    .host(host)
                    .port(port)
                    .user(APP.0)
                    .password_secret(secret.clone())
            };
            let client = Client::connect(&config("localhost")).await.unwrap();
            drop(client);
            // By address: where the connection goes is not known, so the
            // password is not sent.
            let e = Client::connect(&config("127.0.0.1")).await.err().unwrap();
            assert_eq!(e.kind(), ErrorKind::Auth, "{e}");
            assert!(e.to_string().contains("GIONG-E0054"), "{e}");
            assert!(grant::is_refusal(&e), "{e}");
            Ok::<_, io::Error>(())
        })
        .await
        .unwrap();
    });
}

/// A pool stands for the grants of the code that made it, whoever uses it:
/// handed to granted work it reaches its server, and what that work may do
/// itself is told to nobody else. One made by granted work connects under
/// its grant, also for a task that has none. (The server hangs up, so that
/// the pool has a connection to open each time.)
#[test]
fn a_pool_connects_under_the_grants_it_was_made_in() {
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let port = server.local_addr().unwrap().port();
    let reached = || server.accept().map(drop).is_ok();
    // No answer: the attempt ends with its time, which is short.
    let timeout = Duration::from_millis(50);
    let config = || {
        Config::new()
            .host("127.0.0.1")
            .port(port)
            .connect_timeout(timeout)
    };
    let nothing = || Grant::builder("nothing").build().unwrap();
    giong::block_on(async {
        let pool = Pool::new(config(), 2);
        let inside = nothing().scope(|| pool.take()).await;
        let e = inside.map(drop).unwrap_err();
        assert!(!e.to_string().contains("GIONG-E0053"), "{e}");
        assert!(reached());

        let pool = nothing().scope(|| async { Pool::new(config(), 2) }).await;
        for attempt in 1..3 {
            let e = pool.take().await.map(drop).unwrap_err();
            let text = e.to_string();
            assert_eq!(text.matches("GIONG-E0053").count(), 1, "{text}");
            assert!(!text.contains("is the server running"), "{text}");
            assert_eq!(e.giong_code(), Code::GrantDenied);
            assert!(!e.is_transient(), "{e}");
            assert!(grant::is_refusal(&e), "{e}");
            // Refused each time: the pool does not keep a refusal as it
            // keeps the error of a server that is down.
            assert_eq!(pool.stats().connect_errors, attempt);
        }
        assert!(!reached());
    });
}

/// A connection wakes the task that waits for an answer from a task of its
/// own, which has no grant here: a waker that granted code made itself is
/// called, and dropped, under the grant all the same.
#[test]
fn a_waker_of_granted_work_keeps_the_grant() {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Wake, Waker};

    #[derive(Default)]
    struct TriesToListen(Arc<Mutex<Vec<bool>>>);
    impl TriesToListen {
        fn go(&self) {
            let bound = giong::net::TcpListener::bind("127.0.0.1:0");
            self.0.lock().unwrap().push(bound.is_ok());
        }
    }
    impl Wake for TriesToListen {
        fn wake(self: Arc<Self>) {
            self.go();
        }
    }
    impl Drop for TriesToListen {
        fn drop(&mut self) {
            self.go();
        }
    }

    run(|s| async move {
        let client = Client::connect(&s.tcp()).await.unwrap();
        let ping = cmd("PING");
        let mut query = pin!(client.query::<String>(&ping));
        let tried = Arc::default();
        let nothing = Grant::builder("nothing").build().unwrap();
        let poll = nothing.scope(|| async {
            let waker = Waker::from(Arc::new(TriesToListen(Arc::clone(&tried))));
            let polled = query.as_mut().poll(&mut Context::from_waker(&waker));
            assert!(polled.is_pending());
        });
        poll.await;
        let called = async {
            // Woken, then dropped.
            while tried.lock().unwrap().len() < 2 {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let limit = Duration::from_secs(30);
        giong::time::timeout(limit, called)
            .await
            .expect("not woken");
        query.await.unwrap();
        assert_eq!(*tried.lock().unwrap(), [false, false]);
    });
}
