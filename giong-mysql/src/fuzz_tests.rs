//! Randomised robustness tests: whatever a server (or a URL, or a key file)
//! sends, the parsers return a verdict without panicking.

use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use crate::auth;
use crate::client::Client;
use crate::config::Config;
use crate::error::ErrorKind;
use crate::fuzzing::{
    all_columns, as_reads, check_payload, commands, framing, pieces, reads, rows, server, session,
    Memory,
};
use crate::protocol;
use crate::protocol::status;
use crate::row::Column;

/// xorshift64*: deterministic, so a failure can be reproduced from its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const INTERESTING: &[u8] = b"\0\xff\xfe\xfd\xfc\xfb\x7f\x80\x01\x02\x03\x04\x0a\x0c=&:/?@%[]-";

fn mutate(rng: &mut Rng, input: &mut Vec<u8>) {
    for _ in 0..1 + rng.below(4) {
        if input.is_empty() {
            input.push(rng.next() as u8);
            continue;
        }
        let at = rng.below(input.len());
        match rng.below(6) {
            0 => input[at] = rng.next() as u8,
            1 => input[at] = INTERESTING[rng.below(INTERESTING.len())],
            2 => {
                input.remove(at);
            }
            3 => input.insert(at, INTERESTING[rng.below(INTERESTING.len())]),
            4 => {
                let end = (at + 1 + rng.below(8)).min(input.len());
                let piece = input[at..end].to_vec();
                let to = rng.below(input.len());
                input.splice(to..to, piece);
            }
            _ => input.truncate(at),
        }
    }
}

fn packet(seq: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    protocol::packet(&mut out, seq, |o| o.extend_from_slice(payload));
    out
}

fn column_def(name: &str, ty: u8, flags: u16, collation: u16) -> Vec<u8> {
    let mut p = Vec::new();
    for part in ["def", "giong", "t", "t", name, name] {
        protocol::put_lenenc_bytes(&mut p, part.as_bytes());
    }
    p.push(0x0C);
    p.extend_from_slice(&collation.to_le_bytes());
    p.extend_from_slice(&255u32.to_le_bytes());
    p.push(ty);
    p.extend_from_slice(&flags.to_le_bytes());
    p.extend_from_slice(&[0, 0, 0]);
    p
}

/// The payloads of a plausible conversation, to start mutating from.
fn seed_payloads() -> Vec<Vec<u8>> {
    let mut greeting = vec![10];
    greeting.extend_from_slice(b"8.0.46\0");
    greeting.extend_from_slice(&9u32.to_le_bytes());
    greeting.extend_from_slice(b"abcdefgh\0");
    greeting.extend_from_slice(&0xFFFFu16.to_le_bytes());
    greeting.push(255);
    greeting.extend_from_slice(&2u16.to_le_bytes());
    greeting.extend_from_slice(&0xDFFFu16.to_le_bytes());
    greeting.push(21);
    greeting.extend_from_slice(&[0; 10]);
    greeting.extend_from_slice(b"ijklmnopqrst\0caching_sha2_password\0");
    vec![
        greeting,
        vec![0, 1, 7, 2, 0, 0, 0],
        vec![0xFE, 0, 0, 0x22, 0, 0, 0],
        b"\xff\x26\x04#23000Duplicate entry '1' for key 'PRIMARY'".to_vec(),
        b"\xff\x26\x04Duplicate entry without a SQLSTATE".to_vec(),
        vec![0, 1, 0, 0, 0, 2, 0, 1, 0, 0, 0, 0],
        column_def("id", 8, 32, 63),
        column_def("name", 253, 0, 255),
        column_def("at", 12, 0, 63),
    ]
}

#[test]
fn the_packet_parsers_never_panic() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let seeds = seed_payloads();
    for _ in 0..20_000 {
        let mut input = seeds[rng.below(seeds.len())].clone();
        mutate(&mut rng, &mut input);
        check_payload(&input);
    }
}

#[test]
fn packets_are_framed_whatever_the_bytes() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut stream = Vec::new();
    for (i, p) in seed_payloads().iter().enumerate() {
        stream.extend(packet(i as u8, p));
    }
    for _ in 0..5_000 {
        let mut input = stream.clone();
        mutate(&mut rng, &mut input);
        let limit = [16, 100, 1 << 20][rng.below(3)];
        // Fed in pieces of random size, as the network might.
        framing(&input, limit, |left| 1 + rng.below(left));
    }
}

#[test]
fn rows_and_values_never_panic() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let all = all_columns();
    for _ in 0..10_000 {
        let n = 1 + rng.below(4);
        let cols: Vec<Column> = (0..n).map(|_| all[rng.below(all.len())].clone()).collect();
        let mut payload = vec![0, 0];
        payload.resize(2 + (n + 9) / 8, 0);
        for _ in 0..rng.below(40) {
            payload.push(rng.next() as u8);
        }
        mutate(&mut rng, &mut payload);
        rows(&payload, &cols);
    }
}

#[test]
fn urls_and_key_files_never_panic() {
    let mut rng = Rng(0x94D0_49BB_1331_11EB);
    let urls = [
        "mysql://app:s%40cret@db.internal:3306/shop?ssl-mode=VERIFY_IDENTITY&connect-timeout=5",
        "mysql://app@[::1]:3307/shop?ssl-mode=DISABLED&application-name=x",
        "mysql://app@/shop?socket=/var/run/mysqld/mysqld.sock",
    ];
    for _ in 0..10_000 {
        let mut input = urls[rng.below(urls.len())].as_bytes().to_vec();
        mutate(&mut rng, &mut input);
        let _ = Config::from_url(&String::from_utf8_lossy(&input));
    }
    let pem = auth::tests::PUBLIC_PEM.as_bytes();
    for _ in 0..2_000 {
        let mut input = pem.to_vec();
        mutate(&mut rng, &mut input);
        crate::fuzzing::check_public_key(&input);
    }
}

/// Scripts a real server could send, named, with the two bytes that choose
/// what the client asks: the seeds of the `session` fuzz target.
fn session_scripts() -> Vec<(&'static str, [u8; 2], Vec<u8>)> {
    let ac = status::AUTOCOMMIT;
    let in_tx = status::AUTOCOMMIT | status::IN_TRANS;
    let more = status::AUTOCOMMIT | status::MORE_RESULTS_EXISTS;
    let mut out = Vec::new();

    let mut prepare = Vec::new();
    server::prepared(&mut prepare, 1, 1);
    let mut result = Vec::new();
    server::result(&mut result, &[1], 42);
    out.push((
        "query",
        [0x01, 0],
        as_reads(&[prepare.clone(), result.clone()]),
    ));

    let mut batch = Vec::new();
    server::packet(&mut batch, 1, &server::ok(more));
    server::text_result(&mut batch, 2, "1", ac);
    out.push(("batch", [0x04, 0], as_reads(&[batch.clone()])));
    // On a shared connection, a reset follows the batch.
    out.push((
        "batch shared",
        [0x14, 0],
        as_reads(&[
            batch,
            server::single(&server::ok(ac)),
            server::single(&server::ok(ac)),
        ]),
    ));

    let mut delete = Vec::new();
    server::prepared(&mut delete, 2, 1);
    out.push((
        "transaction",
        [0x00, 0x01],
        as_reads(&[
            server::single(&server::ok(in_tx)),
            delete.clone(),
            server::single(&server::ok(in_tx)),
            server::single(&server::ok(ac)),
        ]),
    ));
    out.push((
        "deadlock",
        [0x80, 0x01],
        as_reads(&[
            server::single(&server::ok(in_tx)),
            delete,
            server::single(&server::error(1213, "Deadlock found")),
        ]),
    ));

    out.push((
        "sets",
        [0x00, 0x08],
        as_reads(&[prepare.clone(), sets_answer()]),
    ));
    #[cfg(feature = "stream")]
    {
        // More rows than a stream keeps when fuzzing: the reader pauses.
        let mut many = Vec::new();
        server::many(&mut many, 1000);
        out.push((
            "stream",
            [0x00, 0x10],
            as_reads(&[prepare.clone(), many.clone()]),
        ));
        out.push((
            "stream dropped",
            [0x00, 0x30],
            as_reads(&[prepare.clone(), many]),
        ));
    }

    let mut wide = Vec::new();
    server::result(&mut wide, &[0xFD, 0x70, 0x11, 0x01], 1);
    out.push((
        "70000 columns",
        [0x01, 0],
        as_reads(&[prepare.clone(), wide]),
    ));
    out.push((
        "everything",
        [0xFF, 0x07],
        as_reads(&[prepare, result, server::single(&server::ok(ac))]),
    ));
    out
}

#[test]
fn a_scripted_server_is_read_like_a_real_one() {
    // The script answers the execute as soon as the reader asks, before the
    // writer task has copied the execute to `output`. Without the LIFO slot
    // the writer was queued first and runs before this task resumes; with it
    // (`GIONG_LIFO_SLOT=1`), the reader wakes this task alone and yields, so
    // the slot polls this task first and the check below runs before the
    // write.
    let rt = giong::Builder::new().lifo_slot(false);
    rt.block_on(async {
        let (_, _, script) = &session_scripts()[0];
        let output = Rc::new(RefCell::new(Vec::new()));
        let memory = Memory::new(reads(script), output.clone());
        let client = Client::over_memory(memory, Config::new().host("m").user("u"), false);
        let rows = client.query("SELECT ?", &[&1i64]).await.unwrap();
        assert_eq!(rows[0].get::<i64>(0).unwrap(), 42);
        // A prepare, then an execute.
        let written = output.borrow();
        assert_eq!(written[4], 0x16);
        assert_eq!(written[4 + 4 + "SELECT ?".len() + 1], 0x17);
    })
    .unwrap();
}

/// What a server answers a procedure that runs two `SELECT`s: two sets,
/// then the procedure's own OK.
fn sets_answer() -> Vec<u8> {
    let more = status::AUTOCOMMIT | status::MORE_RESULTS_EXISTS;
    let mut out = Vec::new();
    server::set(&mut out, 1, 7, more);
    server::set(&mut out, 5, 8, more);
    server::packet(&mut out, 9, &server::ok(status::AUTOCOMMIT));
    out
}

#[test]
fn every_result_set_is_kept_for_query_sets() {
    giong::block_on(async {
        let mut prepare = Vec::new();
        server::prepared(&mut prepare, 1, 1);
        let script = as_reads(&[prepare, sets_answer()]);
        let memory = Memory::new(reads(&script), Rc::new(RefCell::new(Vec::new())));
        let client = Client::over_memory(memory, Config::new().host("m").user("u"), false);
        let sets = client.query_sets("CALL p(?)", &[&5i64]).await.unwrap();
        assert_eq!(sets.len(), 2);
        assert_eq!(sets[0][0].get::<i64>(0).unwrap(), 7);
        assert_eq!(sets[1][0].get::<i64>("c").unwrap(), 8);
    });
}

#[cfg(feature = "stream")]
#[test]
fn a_stream_pauses_the_reader_and_hands_out_every_row() {
    giong::block_on(async {
        let mut prepare = Vec::new();
        server::prepared(&mut prepare, 1, 1);
        let mut many = Vec::new();
        server::many(&mut many, 1000);
        let script = as_reads(&[prepare, many]);
        // The answer comes in one read: every row is there at once, and
        // only the pause keeps the client from taking them all in.
        let memory = Memory::new(reads(&script), Rc::new(RefCell::new(Vec::new())));
        let mut client = Client::over_memory(memory, Config::new().host("m").user("u"), false);
        let mut rows = client.query_stream("SELECT ?", &[&1i64]).await.unwrap();
        let first = rows.next().await.unwrap().unwrap();
        assert_eq!(first.get::<i64>(0).unwrap(), 1);
        let mut last = 1;
        while let Some(row) = rows.next().await.unwrap() {
            last += 1;
            assert_eq!(row.get::<i64>(0).unwrap(), last);
        }
        assert_eq!(last, 1000);
        assert_eq!(rows.rows_affected(), Some(1000));
    });
}

/// A server that answers each command when it comes.
#[derive(Default)]
struct Wire {
    written: Rc<RefCell<Vec<u8>>>,
    answered: Rc<Cell<usize>>,
}

impl Wire {
    fn client(&self, answers: &[Vec<u8>]) -> Client {
        let memory = Memory::answering(answers, self.written.clone(), self.answered.clone());
        Client::over_memory(memory, Config::new().host("m").user("u"), false)
    }

    /// Polls `statement` as often as it takes to have it wait for its
    /// answer number `answers`, or if `late` until that has come, and drops
    /// it.
    async fn give_up<F: Future>(&self, statement: F, answers: usize, late: bool) {
        let mut statement = Box::pin(statement);
        let before = self.answered.get();
        for n in 1..=answers {
            let waits = poll_fn(|cx| Poll::Ready(statement.as_mut().poll(cx).is_pending()));
            assert!(waits.await, "it does not wait");
            while (n < answers || late) && self.answered.get() < before + n {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
        }
    }

    /// The SQL of the last command.
    fn last(&self) -> String {
        commands(&self.written.borrow()).pop().unwrap().1
    }
}

fn ok_in_transaction() -> Vec<u8> {
    server::single(&server::ok(status::AUTOCOMMIT | status::IN_TRANS))
}

fn ok() -> Vec<u8> {
    server::single(&server::ok(status::AUTOCOMMIT))
}

/// The answer to the prepare of a statement without parameters.
fn prepared() -> Vec<u8> {
    let mut out = Vec::new();
    server::prepared(&mut out, 1, 0);
    out
}

/// Whether a statement is sent at its first poll depends on what the
/// connection has prepared, and on whether a statement before it failed. That
/// it was given up counts all the same.
#[test]
fn a_statement_given_up_before_it_is_sent_stops_the_commit() {
    let failed = |code| server::single(&server::error(code, "no"));
    let mut committed = Vec::new();
    for how in 0..=6 {
        // `late`: what it waited for has come, but it did not go on yet.
        for late in [false, true] {
            giong::block_on(async {
                let answers = match how {
                    // The answer to the ping that follows an error.
                    5 => vec![failed(1064), ok_in_transaction()],
                    // The server is at its limit: another try after a pause.
                    6 => vec![failed(1461), failed(1461), ok_in_transaction()],
                    _ => vec![prepared()],
                };
                let wire = Wire::default();
                let mut client =
                    wire.client(&[vec![ok_in_transaction()], answers, vec![ok()]].concat());
                #[cfg_attr(not(feature = "stream"), allow(unused_mut))]
                let mut tx = client.transaction().await.unwrap();
                let sql = "INSERT INTO t VALUES (1)";
                match how {
                    0 => wire.give_up(tx.query(sql, &[]), 1, late).await,
                    1 => wire.give_up(tx.execute(sql, &[]), 1, late).await,
                    2 => wire.give_up(tx.insert(sql, &[]), 1, late).await,
                    3 => wire.give_up(tx.query_sets(sql, &[]), 1, late).await,
                    #[cfg(feature = "stream")]
                    4 => wire.give_up(tx.query_stream(sql, &[]), 1, late).await,
                    5 => {
                        tx.batch_execute("no SQL").await.unwrap_err();
                        wire.give_up(tx.batch_execute(sql), 1, late).await;
                    }
                    6 => wire.give_up(tx.execute(sql, &[]), 2, late).await,
                    _ => return,
                }
                let Err(e) = tx.commit().await else {
                    return committed.push((how, late));
                };
                assert!(e.to_string().contains("given up"), "{e}");
                while client.in_flight() > 0 {
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
                assert_eq!(wire.last(), "ROLLBACK");
            });
        }
    }
    assert_eq!(committed, [], "(how, late)");
}

/// The statements of several tasks share a connection. A waker that an
/// application wrote may panic: that ended the task that reads the
/// connection, and every other statement on it waited for good.
#[test]
fn a_waker_that_panics_holds_up_no_other_statement() {
    /// What it panics with may panic as well, when it is dropped.
    struct Panics;
    impl Drop for Panics {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                panic!("this payload panics");
            }
        }
    }
    struct Broken;
    impl std::task::Wake for Broken {
        fn wake(self: std::sync::Arc<Self>) {
            std::panic::panic_any(Panics);
        }
    }
    giong::block_on(async {
        let wire = Wire::default();
        let client = wire.client(&[ok(), ok()]);
        let waker = std::task::Waker::from(std::sync::Arc::new(Broken));
        let mut broken = Box::pin(client.batch_execute("DO 1"));
        let polled = broken
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker));
        assert!(polled.is_pending());
        let next = client.batch_execute("DO 2");
        let next = giong::time::timeout(Duration::from_secs(20), next).await;
        next.expect("nobody reads the connection").unwrap();
        // What it was to tell of is there.
        broken.await.unwrap();
    });
}

#[test]
fn a_statement_that_fails_before_it_is_sent_is_not_given_up() {
    giong::block_on(async {
        let wire = Wire::default();
        let mut client = wire.client(&[
            prepared(),
            ok_in_transaction(),
            prepared(),
            server::single(&server::error(1064, "no")),
            // To the ping, and to the commit.
            ok_in_transaction(),
            ok(),
        ]);
        // Given up outside a transaction, it is none of the next one's.
        wire.give_up(client.query("SELECT 1", &[]), 1, false).await;
        let tx = client.transaction().await.unwrap();
        let e = tx.execute("SELECT 2", &[&1i64]).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Type, "{e}");
        let e = tx.execute("no SQL", &[]).await.unwrap_err();
        assert_eq!(e.server_code(), Some(1064), "{e}");
        tx.commit().await.unwrap();
        assert_eq!(wire.last(), "COMMIT");
    });
}

#[test]
fn a_result_with_more_columns_than_mysql_allows_is_refused() {
    // MySQL allows 4,096 columns; a count above 65,535 would make the
    // client keep definitions for as long as the server sends them.
    for count in [
        &[0xFD, 0x70, 0x11, 0x01][..],
        &[0xFE, 0, 0, 0, 0, 1, 0, 0, 0],
    ] {
        giong::block_on(async {
            let mut prepare = Vec::new();
            server::prepared(&mut prepare, 1, 0);
            let mut wide = Vec::new();
            server::result(&mut wide, count, 1);
            let memory = Memory::new(
                reads(&as_reads(&[prepare, wide])),
                Rc::new(RefCell::new(Vec::new())),
            );
            let client = Client::over_memory(memory, Config::new().host("m").user("u"), false);
            let e = client.query("SELECT 1", &[]).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Protocol, "{e}");
            assert!(e.to_string().contains("columns"), "{e}");
        });
    }
}

#[test]
fn sessions_with_a_hostile_server_end_every_request() {
    let scripts = session_scripts();
    giong::block_on(async {
        // As written: the scripts are what a server would send.
        for (_, ops, script) in &scripts {
            session(*ops, reads(script)).await;
        }
        // Mutated, cut anywhere, with any requests.
        let mut rng = Rng(0xA076_1D64_78BD_642F);
        for _ in 0..3_000 {
            let (_, ops, script) = &scripts[rng.below(scripts.len())];
            let mut bytes = reads(script).into_iter().flatten().collect::<Vec<u8>>();
            mutate(&mut rng, &mut bytes);
            let ops = if rng.below(4) == 0 {
                [rng.next() as u8, rng.next() as u8]
            } else {
                *ops
            };
            let seed = if rng.below(3) == 0 {
                0
            } else {
                rng.next() as u8 | 1
            };
            session(ops, pieces(seed, &bytes)).await;
        }
    });
    // The seeds of the fuzz target are these scripts.
    if let Some(dir) = std::env::var_os("GIONG_WRITE_SEEDS") {
        let dir = std::path::Path::new(&dir);
        std::fs::create_dir_all(dir).unwrap();
        for (name, ops, script) in &scripts {
            let mut seed = ops.to_vec();
            seed.extend_from_slice(script);
            std::fs::write(dir.join(name.replace(' ', "-")), seed).unwrap();
        }
    }
}

/// At the server's limit on prepared statements, the prepares of a connection
/// take turns. A statement whose future was not polled again while it had the
/// turn, or was the next one to have it, held up all others for good.
#[test]
fn a_statement_that_is_no_longer_polled_does_not_keep_the_turn() {
    giong::block_on(async {
        let at_limit = || server::single(&server::error(1461, "too many"));
        let [p, o] = [prepared, ok];
        let wire = Wire::default();
        // The first one is refused twice. Then each is prepared, and runs.
        let client = wire.client(&[at_limit(), at_limit(), p(), p(), p(), o(), o(), o()]);
        let mut first = Box::pin(client.execute("DO 1", &[]));
        for answers in 1..=2 {
            let waits = poll_fn(|cx| Poll::Ready(first.as_mut().poll(cx).is_pending()));
            assert!(waits.await, "it does not wait");
            while wire.answered.get() < answers {
                giong::time::sleep(Duration::from_millis(1)).await;
            }
        }
        let mut second = Box::pin(client.execute("DO 2", &[]));
        let waits = poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx).is_pending()));
        assert!(waits.await, "it does not wait");
        let next = client.execute("DO 3", &[]);
        let next = giong::time::timeout(Duration::from_secs(30), next).await;
        next.expect("held up by a statement that is not polled")
            .unwrap();
        // Polled again, they go on.
        first.await.unwrap();
        second.await.unwrap();
    });
}
