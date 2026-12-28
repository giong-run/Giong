//! Capability grants (`unstable-grants`): the password as a secret, revealed
//! only to the server it is bound to, and the grants a pool connects under
//! and a statement is cancelled under.

use std::cell::RefCell;
use std::io;
use std::rc::Rc;
use std::time::Duration;

use giong::error::Code;
use giong::grant::{self, Grant, Secret};
use giong::net::{TcpListener, TcpStream};
use giong_mysql::{Client, Config, ErrorKind, Pool};

use crate::run;
use crate::server::{DATABASE, NATIVE_USER};

#[test]
fn a_password_secret_goes_only_to_its_server() {
    run(|s| async move {
        // mysql_native_password: one round trip, with no TLS or RSA key to
        // set up for the password.
        if !s.has_native {
            eprintln!("skipping: the server has no mysql_native_password");
            return;
        }
        let port = s.port;
        let password = Secret::new("MYSQL", NATIVE_USER.1.as_bytes().to_vec());
        let g = Grant::builder("mysql")
            .connect(&format!("localhost:{port}"))
            .connect(&format!("127.0.0.1:{port}"))
            .secret(&password, &format!("localhost:{port}"))
            .build()
            .unwrap();
        g.scope(|| async {
            let secret = grant::secret("MYSQL")?;
            let config = |host: &str| {
                Config::new()
                    .host(host)
                    .port(port)
                    .user(NATIVE_USER.0)
                    .database(DATABASE)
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
        assert!(!reached());
    });
}

/// A stand-in for a server: every user gets in, each session is
/// connection 7, and every statement succeeds. What it was asked to do goes
/// to `asked`.
async fn stand_in(stream: TcpStream, asked: Rc<RefCell<Vec<String>>>) {
    fn packet(seq: u8, body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32).to_le_bytes()[..3].to_vec();
        out.push(seq);
        out.extend_from_slice(body);
        out
    }
    const OK: [u8; 7] = [0, 0, 0, 2, 0, 0, 0];
    // Of the protocol's capabilities, those giong-mysql needs, without TLS.
    let caps = 0x013f_a28f_u32.to_le_bytes();
    let mut hello = b"\x0a8.0.30\0\x07\0\0\0abcdefgh\0".to_vec();
    hello.extend_from_slice(&[caps[0], caps[1], 45, 2, 0, caps[2], caps[3], 21]);
    hello.extend_from_slice(&[0; 10]);
    hello.extend_from_slice(b"ijklmnopqrst\0mysql_native_password\0");
    let mut answer = packet(0, &hello);
    let (mut received, mut login) = (Vec::new(), true);
    while stream.write_all(answer).await.0.is_ok() {
        answer = Vec::new();
        match stream.recv().await {
            Ok(chunk) if !chunk.is_empty() => received.extend_from_slice(&chunk),
            _ => return,
        }
        while let Some(&[a, b, c, seq]) = received.first_chunk() {
            let len = u32::from_le_bytes([a, b, c, 0]) as usize;
            if received.len() < 4 + len {
                break;
            }
            let body: Vec<_> = received.drain(..4 + len).skip(4).collect();
            if std::mem::take(&mut login) {
                answer.extend(packet(seq + 1, &OK));
                continue;
            }
            let sql = String::from_utf8_lossy(&body[1..]).into_owned();
            if sql.starts_with("SELECT") {
                // What the session makes of its settings, in five columns.
                answer.extend(packet(1, &[5]));
                (2..7).for_each(|seq| answer.extend(packet(seq, b"\x03def")));
                let row = b"\x07utf8mb4\x07utf8mb4\x07utf8mb4\x010\x08server-1";
                answer.extend(packet(7, row));
                answer.extend(packet(8, &[0xfe, 0, 0, 2, 0, 0, 0]));
            } else {
                answer.extend(packet(1, &OK));
            }
            asked.borrow_mut().push(sql);
        }
    }
}

/// A cancel request goes to the address that the connection went to, which
/// a grant by name does not allow as an address, and with a password that is
/// for that name; and whoever was handed a connection may stop what it runs.
#[test]
fn a_statement_is_cancelled_under_the_grants_of_its_connection() {
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked = Rc::new(RefCell::new(Vec::new()));
        let to = asked.clone();
        giong::spawn(async move {
            while let Ok(stream) = listener.accept().await {
                giong::spawn(stand_in(stream, to.clone()));
            }
        });
        let cancelled = || {
            let mut asked = asked.borrow_mut();
            let killed = asked.iter().filter(|sql| *sql == "KILL QUERY 7").count();
            asked.clear();
            killed
        };
        let config = || Config::new().host("localhost").port(port).user("u");
        let server = &format!("localhost:{port}");
        let password = Secret::new("MYSQL", b"secret".to_vec());
        let g = Grant::builder("mysql").connect(server);
        let g = g.secret(&password, server).build().unwrap();
        let work = async {
            let client = Client::connect(&config()).await.unwrap();
            client.cancel_token().cancel().await.unwrap();
            assert_eq!(cancelled(), 1);
            let config = config().password_secret(grant::secret("MYSQL")?);
            let client = Client::connect(&config).await.unwrap();
            client.cancel_token().cancel().await.unwrap();
            assert_eq!(cancelled(), 1);
            Ok::<_, io::Error>(())
        };
        g.scope(|| work).await.unwrap();

        // Of a pool from outside.
        let pool = Pool::new(config(), 1);
        let nothing = Grant::builder("nothing").build().unwrap();
        let work = async {
            let client = pool.get().await.unwrap();
            client.cancel_token().cancel().await.unwrap();
            Ok::<_, io::Error>(())
        };
        nothing.scope(|| work).await.unwrap();
        assert_eq!(cancelled(), 1);
    });
}
