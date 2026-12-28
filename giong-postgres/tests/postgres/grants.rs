//! Capability grants (`unstable-grants`): the password as a secret, revealed
//! only to the server it is bound to, and the grants a pool connects under.

use std::io;
use std::time::Duration;

use giong::error::Code;
use giong::grant::{self, Grant, Secret};
use giong_postgres::{Client, Config, ErrorKind, Pool};

use crate::run;
use crate::server::SCRAM_USER;

#[test]
fn a_password_secret_goes_only_to_its_server() {
    run(|s| async move {
        let port = s.port;
        let password = Secret::new("PG", SCRAM_USER.1.as_bytes().to_vec());
        let g = Grant::builder("postgres")
            .connect(&format!("localhost:{port}"))
            .connect(&format!("127.0.0.1:{port}"))
            .secret(&password, &format!("localhost:{port}"))
            .build()
            .unwrap();
        g.scope(|| async {
            let secret = grant::secret("PG")?;
            let config = |host: &str| {
                Config::new()
                    .host(host)
                    .port(port)
                    .user(SCRAM_USER.0)
                    .database("postgres")
                    .password_secret(secret.clone())
            };
            let client = Client::connect(&config("localhost")).await.unwrap();
            let row = client.query_one("SELECT 1", &[]).await.unwrap();
            assert_eq!(row.get::<i32>(0).unwrap(), 1);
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
            .user("u")
    };
    let nothing = || Grant::builder("nothing").build().unwrap();
    giong::block_on(async {
        let pool = Pool::new(config(), 2);
        let inside = nothing().scope(|| pool.get()).await;
        let e = inside.map(drop).unwrap_err();
        assert!(!e.to_string().contains("GIONG-E0053"), "{e}");
        assert!(reached());

        let pool = nothing().scope(|| async { Pool::new(config(), 2) }).await;
        for attempt in 1..3 {
            let e = pool.get().await.map(drop).unwrap_err();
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
        // Nor is one opened besides those it counts.
        let e = pool.connect_outside().await.map(drop).unwrap_err();
        assert_eq!(e.giong_code(), Code::GrantDenied, "{e}");
        assert!(!reached());
    });
}

/// With several hosts, or with an attribute asked for, too: all refused is a
/// refusal, which says of each host why, once.
#[test]
fn several_hosts_that_are_all_refused_are_a_refusal() {
    use giong_postgres::TargetSessionAttrs;
    // Nobody listens there.
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let down = free.local_addr().unwrap();
    drop(free);
    let grant = Grant::builder("one of them").connect(&down.to_string());
    let grant = grant.build().unwrap();
    let config = || Config::new().host("db1.test").port(5432).user("u");
    let connect = async |config: Config| {
        let e = grant.scope(|| Client::connect(&config)).await;
        e.map(drop).unwrap_err()
    };
    giong::block_on(async {
        let first = "connect db1.test:5432";
        let both = [first, "connect db2.test:5433"];
        for (config, missing) in [
            (config().fallback_host("db2.test", 5433), &both[..]),
            (
                config().target_session_attrs(TargetSessionAttrs::ReadWrite),
                &both[..1],
            ),
        ] {
            let e = connect(config).await;
            assert!(grant::is_refusal(&e) && !e.is_transient(), "{e}");
            assert_eq!(e.giong_code(), Code::GrantDenied, "{e}");
            let text = e.to_string();
            assert_eq!(text.matches("GIONG-E0053").count(), 1, "{text}");
            assert!(!text.contains("is the server running"), "{text}");
            for rule in missing {
                assert_eq!(text.matches(rule).count(), 1, "{text}");
            }
        }
        // That one of them is down may be over soon.
        let one_down = config().fallback_host("127.0.0.1", down.port());
        let e = connect(one_down).await;
        assert!(!grant::is_refusal(&e) && e.is_transient(), "{e}");
        let text = e.to_string();
        assert!(text.contains("db1.test:5432: GIONG-E0053: "), "{text}");
        assert!(text.contains(first), "{text}");
    });
}

/// Whoever was handed a connection may stop what it runs: a cancel request,
/// which goes over a connection of its own, does so under the grants the
/// first one was opened under.
#[test]
fn a_statement_is_cancelled_under_the_grants_of_its_connection() {
    run(|s| async move {
        let config = Config::new().host("localhost").port(s.port);
        let config = config.user(SCRAM_USER.0).password(SCRAM_USER.1);
        let pool = Pool::new(config.database("postgres"), 1);
        let nothing = Grant::builder("nothing").build().unwrap();
        let work = async {
            let client = pool.get().await.unwrap();
            let token = client.cancel_token();
            let sleep = giong::spawn(async move {
                let ran = client.query("SELECT pg_sleep(60)", &[]).await;
                ran.map(drop).unwrap_err()
            });
            // Until the statement has reached the server, a request stops
            // nothing.
            let e = loop {
                token.cancel().await.unwrap();
                giong::time::sleep(Duration::from_millis(20)).await;
                if sleep.is_finished() {
                    break sleep.await.unwrap();
                }
            };
            Ok::<_, io::Error>(e)
        };
        let e = nothing.scope(|| work).await.unwrap();
        // query_canceled
        assert_eq!(e.server_code(), Some("57014"), "{e}");
    });
}

/// A connection wakes the task that waits for an answer from a task of its
/// own, which has no grant here: a waker that granted code made itself is
/// called, and dropped, under the grant all the same.
#[test]
fn a_waker_of_granted_work_keeps_the_grant() {
    use std::future::Future;
    use std::pin::Pin;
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
        let client = Client::connect(&s.local()).await.unwrap();
        // In the line of a pool, for its connection and for a place on it.
        let pool = Pool::new(s.local(), 1);
        type Waiting<'a> = Pin<Box<dyn Future<Output = ()> + 'a>>;
        let waiting: [(&str, Waiting); 3] = [
            (
                "an answer",
                Box::pin(async { drop(client.query_one("SELECT 1", &[]).await.unwrap()) }),
            ),
            (
                "a connection",
                Box::pin(async { drop(pool.get().await.unwrap()) }),
            ),
            (
                "a place",
                Box::pin(async { drop(pool.query("SELECT 1", &[]).await.unwrap()) }),
            ),
        ];
        for (what, mut waits) in waiting {
            let taken = pool.get().await.unwrap();
            let tried = Arc::default();
            let nothing = Grant::builder("nothing").build().unwrap();
            let poll = nothing.scope(|| async {
                let waker = Waker::from(Arc::new(TriesToListen(Arc::clone(&tried))));
                let polled = waits.as_mut().poll(&mut Context::from_waker(&waker));
                assert!(polled.is_pending(), "{what}");
            });
            poll.await;
            drop(taken);
            let called = async {
                // Woken, then dropped.
                while tried.lock().unwrap().len() < 2 {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
            };
            let limit = Duration::from_secs(30);
            giong::time::timeout(limit, called)
                .await
                .unwrap_or_else(|_| panic!("not woken: {what}"));
            waits.await;
            assert!(!tried.lock().unwrap().contains(&true), "{what}");
        }
    });
}
