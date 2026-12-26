//! `LISTEN`/`NOTIFY` (the `listen` feature): `Pool::listen` and `Listener`.
//!
//! Tests run at once against one server, so each uses channels of its own.

use std::future::{poll_fn, Future};
use std::task::Poll;
use std::time::Duration;

use giong::time::timeout;
use giong_postgres::{Client, ErrorKind, Listener, Notification, Pool};

use crate::run;
use crate::server::Server;

/// Generous: the tests also run under valgrind and ThreadSanitizer.
const WAIT: Duration = Duration::from_secs(30);

async fn next(listener: &mut Listener) -> Notification {
    timeout(WAIT, listener.recv())
        .await
        .expect("a notification within the wait")
        .expect("a notification, not an error")
}

async fn notify(client: &Client, channel: &str, payload: &str) {
    client
        .execute("SELECT pg_notify($1, $2)", &[&channel, &payload])
        .await
        .unwrap();
}

async fn pid(client: &Client) -> i32 {
    client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0)
        .unwrap()
}

/// Ends the server sessions listening to `channel` (their last statement
/// named it).
fn terminate_listeners(s: &Server, channel: &str) {
    let ended = s.psql(&format!(
        "SELECT count(*) FROM (SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE query LIKE '%LISTEN \"{channel}\"%' AND pid <> pg_backend_pid()) t"
    ));
    let ended: u32 = ended.trim().parse().unwrap();
    // A session ended before may still be on its way out.
    assert!(ended >= 1, "a listener session was ended");
}

#[test]
fn notifications_arrive_in_order_with_their_payload_and_sender() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 2);
        let mut listener = pool.listen("order_Jobs").await.unwrap();
        let sender = Client::connect(&s.local()).await.unwrap();
        let sender_pid = pid(&sender).await;
        for i in 0..20 {
            notify(&sender, "order_Jobs", &format!("job {i}")).await;
        }
        // Folded to lower case without quotes: another channel.
        sender
            .batch_execute("NOTIFY order_Jobs, 'x'")
            .await
            .unwrap();
        sender
            .batch_execute("NOTIFY \"order_Jobs\", ''")
            .await
            .unwrap();
        for i in 0..20 {
            let n = next(&mut listener).await;
            assert_eq!(n.channel(), "order_Jobs");
            assert_eq!(n.payload(), format!("job {i}"));
            assert_eq!(n.process_id(), sender_pid);
        }
        assert_eq!(next(&mut listener).await.payload(), "", "no payload");
        assert_eq!(listener.channels().collect::<Vec<_>>(), ["order_Jobs"]);
        // Through the pool's shared connections too.
        pool.execute("SELECT pg_notify('order_Jobs', 'from the pool')", &[])
            .await
            .unwrap();
        assert_eq!(next(&mut listener).await.payload(), "from the pool");
        // The listener's connection is not one of the pool's.
        assert_eq!(pool.stats().taken, 0);
    });
}

#[test]
fn notifications_arrive_when_their_transaction_commits() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 2);
        let mut listener = pool.listen("tx_jobs").await.unwrap();
        let mut conn = pool.get().await.unwrap();
        let tx = conn.transaction().await.unwrap();
        notify(&tx, "tx_jobs", "in the transaction").await;
        notify(&tx, "tx_jobs", "in the transaction").await;
        let other = Client::connect(&s.local()).await.unwrap();
        notify(&other, "tx_jobs", "outside").await;
        assert_eq!(next(&mut listener).await.payload(), "outside");
        tx.commit().await.unwrap();
        assert_eq!(next(&mut listener).await.payload(), "in the transaction");
        // Rolled back: never sent.
        let tx = conn.transaction().await.unwrap();
        notify(&tx, "tx_jobs", "rolled back").await;
        tx.rollback().await.unwrap();
        notify(&other, "tx_jobs", "last").await;
        // The duplicate within the transaction was sent once.
        assert_eq!(next(&mut listener).await.payload(), "last");
    });
}

#[test]
fn more_channels_can_be_listened_to_and_left() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        let mut listener = pool.listen("more_a").await.unwrap();
        listener.listen("more_b").await.unwrap();
        listener.listen("more_b").await.unwrap();
        assert_eq!(
            listener.channels().collect::<Vec<_>>(),
            ["more_a", "more_b"]
        );
        let sender = Client::connect(&s.local()).await.unwrap();
        notify(&sender, "more_a", "1").await;
        notify(&sender, "more_b", "2").await;
        let n = next(&mut listener).await;
        assert_eq!((n.channel(), n.payload()), ("more_a", "1"));
        // Received already, but its channel is left before it is taken.
        listener.unlisten("more_b").await.unwrap();
        listener.unlisten("more_b").await.unwrap();
        notify(&sender, "more_b", "3").await;
        notify(&sender, "more_a", "4").await;
        let n = next(&mut listener).await;
        assert_eq!((n.channel(), n.payload()), ("more_a", "4"));
        assert_eq!(listener.channels().collect::<Vec<_>>(), ["more_a"]);
        // The server listens to what the listener says it does.
        listener.unlisten("more_a").await.unwrap();
        listener.listen("more_c").await.unwrap();
        let listening =
            s.psql("SELECT count(*) FROM pg_stat_activity WHERE query LIKE 'LISTEN \"more_c\"%'");
        assert_eq!(listening.trim(), "1");
        notify(&sender, "more_a", "5").await;
        notify(&sender, "more_c", "6").await;
        let n = next(&mut listener).await;
        assert_eq!((n.channel(), n.payload()), ("more_c", "6"));
    });
}

#[test]
fn channel_names_postgres_would_change_are_refused_before_sending() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        for bad in ["", "a\0b", &"x".repeat(64)] {
            let e = pool.listen(bad).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Statement, "{e}");
            assert!(e.to_string().contains("GIONG-E3011"), "{e}");
        }
        // The longest name and quotes in names work.
        let long = "y".repeat(63);
        let mut listener = pool.listen(&long).await.unwrap();
        listener.listen("names \"quoted\"").await.unwrap();
        let e = listener.listen(&"z".repeat(64)).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Statement, "{e}");
        let sender = Client::connect(&s.local()).await.unwrap();
        notify(&sender, &long, "long").await;
        notify(&sender, "names \"quoted\"", "quoted").await;
        assert_eq!(next(&mut listener).await.payload(), "long");
        assert_eq!(next(&mut listener).await.payload(), "quoted");
    });
}

#[test]
fn manual_reconnect_returns_the_disconnect_and_can_resume_auto_reconnect() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        let mut listener = pool.listen("manual_reopen").await.unwrap();
        listener.set_auto_reconnect(false);
        terminate_listeners(s, "manual_reopen");
        let disconnected = timeout(WAIT, listener.recv()).await.unwrap().unwrap_err();
        assert_ne!(disconnected.kind(), ErrorKind::NotificationsMissed);
        let still_closed = timeout(WAIT, listener.recv()).await.unwrap().unwrap_err();
        assert_eq!(disconnected.kind(), still_closed.kind());

        listener.set_auto_reconnect(true);
        let reopened = timeout(WAIT, listener.recv()).await.unwrap().unwrap_err();
        assert_eq!(reopened.kind(), ErrorKind::NotificationsMissed);
        let sender = Client::connect(&s.local()).await.unwrap();
        notify(&sender, "manual_reopen", "after").await;
        assert_eq!(next(&mut listener).await.payload(), "after");
    });
}

#[test]
fn a_closed_connection_is_opened_again_and_reported_as_missed() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        let mut listener = pool.listen("reopen_a").await.unwrap();
        listener.listen("reopen_b").await.unwrap();
        let sender = Client::connect(&s.local()).await.unwrap();
        notify(&sender, "reopen_a", "before").await;
        // Received before the connection closed: returned first.
        assert_eq!(next(&mut listener).await.payload(), "before");
        terminate_listeners(s, "reopen_b");
        let e = timeout(WAIT, listener.recv()).await.unwrap().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotificationsMissed, "{e}");
        assert!(!e.is_transient());
        let msg = e.to_string();
        assert!(msg.contains("GIONG-E3012"), "{msg}");
        assert!(msg.contains("administrator command"), "says why: {msg}");
        assert!(msg.contains("2 channel"), "{msg}");
        // The new connection listens to both channels.
        notify(&sender, "reopen_b", "after b").await;
        notify(&sender, "reopen_a", "after a").await;
        assert_eq!(next(&mut listener).await.payload(), "after b");
        assert_eq!(next(&mut listener).await.payload(), "after a");
        // A channel listened to while the connection is closed is listened
        // to on the next one.
        terminate_listeners(s, "reopen_b");
        // Let the listener's connection see the end before listening.
        giong::time::sleep(Duration::from_millis(200)).await;
        listener.listen("reopen_c").await.unwrap();
        let e = timeout(WAIT, listener.recv()).await.unwrap().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotificationsMissed, "{e}");
        notify(&sender, "reopen_c", "c").await;
        assert_eq!(next(&mut listener).await.payload(), "c");
    });
}

#[test]
fn opening_a_new_connection_is_tried_again_until_it_works() {
    run(|s| async move {
        s.psql("CREATE ROLE listen_retry LOGIN");
        let config = s.local().user("listen_retry");
        let pool = Pool::new(config, 1);
        let mut listener = pool.listen("retry_jobs").await.unwrap();
        s.psql("ALTER ROLE listen_retry NOLOGIN");
        terminate_listeners(s, "retry_jobs");
        // The server refuses the new connection: the error says so, and the
        // next call tries again.
        for _ in 0..2 {
            let e = timeout(WAIT, listener.recv()).await.unwrap().unwrap_err();
            assert_ne!(e.kind(), ErrorKind::NotificationsMissed, "{e}");
            assert!(e.to_string().contains("not permitted to log in"), "{e}");
            assert!(e.to_string().contains("the next recv tries again"), "{e}");
        }
        s.psql("ALTER ROLE listen_retry LOGIN");
        let e = timeout(WAIT, listener.recv()).await.unwrap().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotificationsMissed, "{e}");
        let sender = Client::connect(&s.local()).await.unwrap();
        notify(&sender, "retry_jobs", "back").await;
        assert_eq!(next(&mut listener).await.payload(), "back");
    });
}

#[test]
fn notifications_beyond_the_limit_are_thrown_away_and_reported() {
    run(|s| async move {
        // Room for a few notifications only.
        let pool = Pool::new(s.local().max_result_size(1000), 1);
        let mut listener = pool.listen("limit_jobs").await.unwrap();
        let sender = Client::connect(&s.local()).await.unwrap();
        let payload = "p".repeat(100);
        sender
            .execute(
                "SELECT pg_notify('limit_jobs', $1 || i) FROM generate_series(1, 50) i",
                &[&payload],
            )
            .await
            .unwrap();
        notify(&sender, "limit_jobs", "marker").await;
        // A round trip on the listener's connection: PostgreSQL sends the
        // notifications that were sent before it ahead of its answer.
        listener.listen("limit_sync").await.unwrap();
        let e = timeout(WAIT, listener.recv()).await.unwrap().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotificationsMissed, "{e}");
        assert!(e.to_string().contains("max_result_size"), "{e}");
        // What came after the loss is kept; the listener goes on.
        loop {
            let n = next(&mut listener).await;
            if n.payload() == "marker" {
                break;
            }
        }
        notify(&sender, "limit_jobs", "next").await;
        assert_eq!(next(&mut listener).await.payload(), "next");
    });
}

#[test]
fn recv_dropped_while_waiting_loses_nothing() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        let mut listener = pool.listen("cancel_jobs").await.unwrap();
        assert!(timeout(Duration::from_millis(50), listener.recv())
            .await
            .is_err());
        let sender = Client::connect(&s.local()).await.unwrap();
        notify(&sender, "cancel_jobs", "kept").await;
        assert_eq!(next(&mut listener).await.payload(), "kept");
        // Dropped while opening a new connection: the next call opens one
        // and still reports what was missed.
        terminate_listeners(s, "cancel_jobs");
        giong::time::sleep(Duration::from_millis(200)).await;
        {
            let mut recv = std::pin::pin!(listener.recv());
            poll_fn(|cx| {
                assert!(recv.as_mut().poll(cx).is_pending(), "still connecting");
                Poll::Ready(())
            })
            .await;
        }
        let e = timeout(WAIT, listener.recv()).await.unwrap().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotificationsMissed, "{e}");
        notify(&sender, "cancel_jobs", "after").await;
        assert_eq!(next(&mut listener).await.payload(), "after");
    });
}

#[test]
fn dropping_the_listener_ends_its_session() {
    run(|s| async move {
        let pool = Pool::new(s.local(), 1);
        let listener = pool.listen("drop_jobs").await.unwrap();
        let count = || {
            s.psql("SELECT count(*) FROM pg_stat_activity WHERE query LIKE 'LISTEN \"drop_jobs\"%'")
                .trim()
                .to_owned()
        };
        assert_eq!(count(), "1");
        drop(listener);
        for _ in 0..300 {
            if count() == "0" {
                return;
            }
            giong::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the listener's session is still there");
    });
}
