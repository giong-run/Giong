//! Several hosts: falling back past one that cannot be reached, and
//! `target_session_attrs` choosing between a primary and its hot standby.

use std::rc::Rc;
use std::time::Duration;

use giong::time::{sleep, timeout};
use giong_postgres::{Client, Config, ErrorKind, Pool, TargetSessionAttrs};

use crate::run;
use crate::server::{free_port, Server, Standby};

/// Where a server listens: its socket directory and port.
type Socket = (String, u16);

fn primary(s: &Server) -> Socket {
    (s.socket_dir.to_str().unwrap().to_owned(), s.port)
}

fn standby(s: &Server) -> Socket {
    let standby: &Standby = s.standby();
    (
        standby.socket_dir.to_str().unwrap().to_owned(),
        standby.port,
    )
}

fn config(at: &Socket) -> Config {
    Config::new()
        .host(&at.0)
        .port(at.1)
        .user("postgres")
        .database("postgres")
        .connect_timeout(Duration::from_secs(5))
}

/// Both servers in the order given.
fn both(first: &Socket, second: &Socket, attrs: TargetSessionAttrs) -> Config {
    config(first)
        .fallback_host(&second.0, second.1)
        .target_session_attrs(attrs)
}

async fn in_recovery(client: &Client) -> bool {
    client
        .query_one("SELECT pg_is_in_recovery()", &[])
        .await
        .unwrap()
        .get(0)
        .unwrap()
}

#[test]
fn a_host_that_cannot_be_reached_is_passed_over() {
    run(|s| async move {
        let (dir, port) = primary(s);
        let config = config(&("127.0.0.1".to_owned(), free_port())).fallback_host(&dir, port);
        let client = Rc::new(Client::connect(&config).await.unwrap());
        assert_eq!(client.query_one("SELECT 1", &[]).await.unwrap().len(), 1);
        // Cancel requests go to the host reached, not the first.
        let token = client.cancel_token();
        let slow = giong::spawn({
            let client = client.clone();
            async move { client.query("SELECT pg_sleep(30)", &[]).await }
        });
        sleep(Duration::from_millis(200)).await;
        token.cancel().await.unwrap();
        let e = timeout(Duration::from_secs(10), slow)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(e.server_code(), Some("57014"), "{e}");

        // A pool opens its connections the same way.
        let pool = Pool::new(config.clone(), 2);
        assert_eq!(pool.query("SELECT 2", &[]).await.unwrap().len(), 1);
    });
}

#[test]
fn read_write_and_primary_skip_the_standby() {
    run(|s| async move {
        for attrs in [TargetSessionAttrs::ReadWrite, TargetSessionAttrs::Primary] {
            let config = both(&standby(s), &primary(s), attrs);
            let client = Client::connect(&config).await.unwrap();
            assert!(!in_recovery(&client).await, "{attrs:?}");
            client
                .execute("CREATE TEMP TABLE t (a int)", &[])
                .await
                .unwrap();
        }
        // Without target_session_attrs, the first host that answers.
        let config = both(&standby(s), &primary(s), TargetSessionAttrs::Any);
        assert!(in_recovery(&Client::connect(&config).await.unwrap()).await);
    });
}

#[test]
fn read_only_standby_and_prefer_standby_skip_the_primary() {
    run(|s| async move {
        for attrs in [
            TargetSessionAttrs::ReadOnly,
            TargetSessionAttrs::Standby,
            TargetSessionAttrs::PreferStandby,
        ] {
            let config = both(&primary(s), &standby(s), attrs);
            let client = Client::connect(&config).await.unwrap();
            assert!(in_recovery(&client).await, "{attrs:?}");
        }
        // No standby among the hosts: prefer-standby takes the primary.
        let config = config(&primary(s))
            .fallback_host("127.0.0.1", free_port())
            .target_session_attrs(TargetSessionAttrs::PreferStandby);
        assert!(!in_recovery(&Client::connect(&config).await.unwrap()).await);
    });
}

#[test]
fn read_only_sessions_on_a_primary_count_as_read_only() {
    run(|s| async move {
        s.psql(
            "DROP ROLE IF EXISTS failover_ro; CREATE ROLE failover_ro LOGIN; \
             ALTER ROLE failover_ro SET default_transaction_read_only = on",
        );
        let ro = config(&primary(s)).user("failover_ro");
        let e = Client::connect(
            &ro.clone()
                .target_session_attrs(TargetSessionAttrs::ReadWrite),
        )
        .await
        .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Connect);
        assert!(e.to_string().contains("read-only"), "{e}");
        let client = Client::connect(&ro.target_session_attrs(TargetSessionAttrs::ReadOnly))
            .await
            .unwrap();
        assert!(!in_recovery(&client).await);
    });
}

#[test]
fn no_host_that_fits_names_every_host_and_why() {
    run(|s| async move {
        let dead = free_port();
        let config = config(&primary(s))
            .fallback_host("127.0.0.1", dead)
            .target_session_attrs(TargetSessionAttrs::Standby);
        let e = Client::connect(&config).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Connect);
        let text = e.to_string();
        assert!(text.contains("target_session_attrs=standby"), "{text}");
        assert!(text.contains("it is not a standby"), "{text}");
        assert!(text.contains(&format!("127.0.0.1:{dead}")), "{text}");
    });
}

#[test]
fn the_url_form_lists_the_hosts() {
    run(|s| async move {
        let (p_dir, p_port) = primary(s);
        let (s_dir, s_port) = standby(s);
        let url = format!(
            "postgres://postgres@/postgres?host={s_dir},{p_dir}&port={s_port},{p_port}\
             &target_session_attrs=read-write"
        );
        let client = Client::connect(&Config::from_url(&url).unwrap())
            .await
            .unwrap();
        assert!(!in_recovery(&client).await);
    });
}
