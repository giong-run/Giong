//! `Config::sentinels` against real sentinels: a primary, a replica and
//! three sentinels for each test, started from the same `redis-server` as
//! the other tests (`--sentinel`) and killed at its end.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use giong_redis::{cmd, Client, Config, ErrorKind, Pool, PubSub};

use crate::key;
use crate::nodes::{free_port, kill, spawn, wait_until};

const MASTER: &str = "giong-primary";

struct Setup {
    primary: u16,
    replica: u16,
    sentinels: Vec<u16>,
    pids: Vec<i32>,
    dir: PathBuf,
}

impl Drop for Setup {
    fn drop(&mut self) {
        for &pid in &self.pids {
            kill(pid);
        }
        // A failed test prints what the servers and sentinels logged: a
        // sentinel that gave up a failover says why there (#858).
        if std::thread::panicking() {
            let ports = [self.primary, self.replica]
                .into_iter()
                .chain(self.sentinels.iter().copied());
            for port in ports {
                let log = std::fs::read_to_string(self.dir.join(format!("{port}.log")));
                eprintln!("--- {port} log:\n{}", log.unwrap_or_default());
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn plain(port: u16) -> Config {
    Config::new().host("127.0.0.1").port(port)
}

/// A connection to the server or sentinel at `port`, once it answers.
async fn direct(config: Config) -> Client {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match Client::connect(&config).await {
            Ok(c) => return c,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                giong::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("{config:?} did not start: {e}"),
        }
    }
}

/// The port of the server `client` is connected to.
async fn port_of(client: &Client) -> u16 {
    let info: String = client.query(&cmd("INFO").arg("server")).await.unwrap();
    info.lines()
        .find_map(|l| l.strip_prefix("tcp_port:"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

impl Setup {
    /// A primary and its replica, watched by three sentinels (quorum 2),
    /// which ask for `sentinel_password` when given one.
    async fn start(sentinel_password: Option<&str>) -> Setup {
        let bin = crate::server::find_bin().expect("redis-server");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000_000;
        let dir = std::env::temp_dir().join(format!("giong-rs-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut ports = Vec::new();
        for _ in 0..5 {
            ports.push(free_port(&ports));
        }
        let mut setup = Setup {
            primary: ports[0],
            replica: ports[1],
            sentinels: ports[2..].to_vec(),
            pids: Vec::new(),
            dir: dir.clone(),
        };
        let server = |port: u16, replica_of: Option<u16>| {
            let mut args: Vec<OsString> = Vec::new();
            for a in ["--port", &port.to_string(), "--bind", "127.0.0.1"] {
                args.push(a.into());
            }
            for a in ["--save", "", "--appendonly", "no"] {
                args.push(a.into());
            }
            args.push("--dir".into());
            args.push(dir.clone().into());
            args.push("--dbfilename".into());
            args.push(format!("dump-{port}.rdb").into());
            if let Some(of) = replica_of {
                for a in ["--replicaof", "127.0.0.1", &of.to_string()] {
                    args.push(a.into());
                }
            }
            args
        };
        let pid = spawn(
            &bin,
            &dir.join(format!("{}.log", setup.primary)),
            &server(setup.primary, None),
        );
        setup.pids.push(pid);
        let pid = spawn(
            &bin,
            &dir.join(format!("{}.log", setup.replica)),
            &server(setup.replica, Some(setup.primary)),
        );
        setup.pids.push(pid);
        let primary = direct(plain(setup.primary)).await;
        let replica = direct(plain(setup.replica)).await;
        crate::nodes::assert_ours(&primary, setup.pids[0]).await;
        crate::nodes::assert_ours(&replica, setup.pids[1]).await;
        wait_until("the replica to sync", || async {
            let info: String = replica
                .query(&cmd("INFO").arg("replication"))
                .await
                .unwrap();
            info.contains("master_link_status:up")
        })
        .await;
        drop(primary);
        for &port in &setup.sentinels {
            let conf = dir.join(format!("sentinel-{port}.conf"));
            let mut text = format!(
                "port {port}\nbind 127.0.0.1\ndir {}\n\
                 sentinel monitor {MASTER} 127.0.0.1 {} 2\n\
                 sentinel down-after-milliseconds {MASTER} 1000\n\
                 sentinel failover-timeout {MASTER} 15000\n",
                dir.display(),
                setup.primary
            );
            if let Some(pw) = sentinel_password {
                text.push_str(&format!("requirepass {pw}\n"));
            }
            std::fs::write(&conf, text).unwrap();
            let pid = spawn(
                &bin,
                &dir.join(format!("{port}.log")),
                &[conf.into(), "--sentinel".into()],
            );
            setup.pids.push(pid);
        }
        // Every sentinel knows the replica and the other two, so that a
        // failover can be agreed on.
        for &port in &setup.sentinels {
            let mut config = plain(port);
            if let Some(pw) = sentinel_password {
                config = config.password(pw);
            }
            let s = direct(config).await;
            let pid = setup.pids[2 + setup.sentinels.iter().position(|p| *p == port).unwrap()];
            crate::nodes::assert_ours(&s, pid).await;
            wait_until("the sentinels to find each other", || async {
                let replicas: Vec<giong_redis::Value> = s
                    .query(&cmd("SENTINEL").arg("REPLICAS").arg(MASTER))
                    .await
                    .unwrap();
                let others: Vec<giong_redis::Value> = s
                    .query(&cmd("SENTINEL").arg("SENTINELS").arg(MASTER))
                    .await
                    .unwrap();
                replicas.len() == 1 && others.len() == 2
            })
            .await;
        }
        setup
    }

    fn addrs(&self) -> Vec<String> {
        self.sentinels
            .iter()
            .map(|p| format!("127.0.0.1:{p}"))
            .collect()
    }

    fn config(&self) -> Config {
        let addrs = self.addrs();
        let addrs: Vec<&str> = addrs.iter().map(String::as_str).collect();
        Config::new().sentinels(MASTER, &addrs)
    }

    /// Fails the primary over to the replica, and waits until every
    /// sentinel names the replica.
    async fn failover(&self) {
        let s = direct(plain(self.sentinels[0])).await;
        // The sentinel gives up a failover whose replica it has not seen
        // promoted within failover-timeout, and does not try again by
        // itself, so a slow runner could leave the primary where it was
        // (#858). Ask again whenever no failover is in progress.
        let deadline = Instant::now() + Duration::from_secs(90);
        'asked: loop {
            if let Err(e) = s
                .query::<()>(&cmd("SENTINEL").arg("FAILOVER").arg(MASTER))
                .await
            {
                // INPROG: one is already running. NOGOODSLAVE: the
                // sentinel has not yet seen the replica since an abort.
                let e = e.to_string();
                assert!(e.contains("INPROG") || e.contains("NOGOODSLAVE"), "{e}");
            }
            loop {
                // In this order: a failover that ends between the two reads
                // shows as the new address, never as an abort.
                let running = failover_in_progress(&s).await;
                let at: Vec<String> = s
                    .query(&cmd("SENTINEL").arg("GET-MASTER-ADDR-BY-NAME").arg(MASTER))
                    .await
                    .unwrap();
                if at[1] == self.replica.to_string() {
                    break 'asked;
                }
                assert!(
                    Instant::now() < deadline,
                    "the sentinel never failed the primary over"
                );
                giong::time::sleep(Duration::from_millis(100)).await;
                if !running {
                    continue 'asked;
                }
            }
        }
        for &port in &self.sentinels {
            let s = direct(plain(port)).await;
            wait_until("every sentinel to name the new primary", || async {
                let at: Vec<String> = s
                    .query(&cmd("SENTINEL").arg("GET-MASTER-ADDR-BY-NAME").arg(MASTER))
                    .await
                    .unwrap();
                at[1] == self.replica.to_string()
            })
            .await;
        }
        let new = direct(plain(self.replica)).await;
        wait_until("the replica to be the primary", || async {
            let role: Vec<giong_redis::Value> = new.query(&cmd("ROLE")).await.unwrap();
            role[0].as_str() == Some("master")
        })
        .await;
    }
}

/// Whether the sentinel `s` is failing the primary over now.
async fn failover_in_progress(s: &Client) -> bool {
    let master: giong_redis::Value = s
        .query(&cmd("SENTINEL").arg("MASTER").arg(MASTER))
        .await
        .unwrap();
    let pairs: Vec<(giong_redis::Value, giong_redis::Value)> = match master {
        giong_redis::Value::Map(pairs) => pairs,
        giong_redis::Value::Array(items) => {
            let mut items = items.into_iter();
            std::iter::from_fn(|| Some((items.next()?, items.next()?))).collect()
        }
        other => panic!("SENTINEL MASTER answered {other:?}"),
    };
    pairs
        .iter()
        .find(|(k, _)| k.as_str() == Some("flags"))
        .and_then(|(_, v)| v.as_str())
        .is_some_and(|flags| flags.contains("failover_in_progress"))
}

fn run<F, Fut>(sentinel_password: Option<&'static str>, f: F)
where
    F: FnOnce(Setup) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    if !crate::nodes::have_redis() {
        return;
    }
    giong::block_on(async move {
        let setup = Setup::start(sentinel_password).await;
        f(setup).await;
    });
}

#[test]
fn every_connection_goes_to_the_primary_and_follows_a_failover() {
    run(None, |setup| async move {
        let config = setup.config();
        let client = Client::connect(&config).await.unwrap();
        assert_eq!(port_of(&client).await, setup.primary);
        // Messages name the server the connection went to.
        assert!(
            format!("{client:?}").contains(&setup.primary.to_string()),
            "{client:?}"
        );
        let k = key("sentinel");
        client.set(&k, "before").await.unwrap();
        let pool = Pool::new(config.clone(), 2);
        let v: Option<String> = pool.query(&cmd("GET").arg(&k)).await.unwrap();
        assert_eq!(v.as_deref(), Some("before"));
        let mut sub = PubSub::connect(&config).await.unwrap();
        sub.subscribe("news").await.unwrap();
        client.publish("news", "one").await.unwrap();
        assert_eq!(sub.next_message().await.unwrap().payload(), b"one");

        // The replica has the key before it takes over.
        let replica = direct(plain(setup.replica)).await;
        wait_until("the replica to have the key", || async {
            replica.get::<Option<String>>(&k).await.unwrap().is_some()
        })
        .await;
        setup.failover().await;

        // A new connection goes to the new primary.
        let client = Client::connect(&config).await.unwrap();
        assert_eq!(port_of(&client).await, setup.replica);
        client.set(&k, "after").await.unwrap();
        // The pool leaves its connections to the old primary as soon as a
        // sentinel announces the failover (+switch-master), well before the
        // sentinels turn the old primary into a replica (about 10 s here,
        // during which it still takes writes, which are then lost).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let info: Result<String, _> = pool.query(&cmd("INFO").arg("server")).await;
            let port = info.ok().and_then(|info| {
                info.lines()
                    .find_map(|l| l.strip_prefix("tcp_port:"))
                    .and_then(|p| p.trim().parse::<u16>().ok())
            });
            if port == Some(setup.replica) {
                break;
            }
            assert!(Instant::now() < deadline, "the pool never moved: {port:?}");
            giong::time::sleep(Duration::from_millis(100)).await;
        }
        pool.query::<()>(&cmd("SET").arg(&k).arg("from the pool"))
            .await
            .unwrap();
        let v: Option<String> = client.get(&k).await.unwrap();
        assert_eq!(v.as_deref(), Some("from the pool"));
        let role: Vec<giong_redis::Value> = pool.query(&cmd("ROLE")).await.unwrap();
        assert_eq!(role[0].as_str(), Some("master"));

        // The pool's watch on the sentinels ends with it.
        drop(pool);
        for &port in &setup.sentinels {
            let s = direct(plain(port)).await;
            wait_until("the pool's subscription to close", || async {
                let list: String = s.query(&cmd("CLIENT").arg("LIST")).await.unwrap();
                !list.lines().any(|l| l.contains("cmd=subscribe"))
            })
            .await;
        }
    });
}

#[test]
fn urls_and_the_sentinels_password() {
    run(Some("sentinel-secret"), |setup| async move {
        let list = setup.addrs().join(",");
        // The URL, with the sentinels' password as a parameter.
        let url = format!("redis+sentinel://{list}/{MASTER}/2?sentinel-password=sentinel-secret");
        let config = Config::from_url(&url).unwrap();
        let client = Client::connect(&config).await.unwrap();
        assert_eq!(port_of(&client).await, setup.primary);
        let db: i64 = client
            .query(&cmd("CLIENT").arg("INFO"))
            .await
            .map(|info: String| {
                info.split_whitespace()
                    .find_map(|f| f.strip_prefix("db="))
                    .unwrap()
                    .parse()
                    .unwrap()
            })
            .unwrap();
        assert_eq!(db, 2);
        // The same in code.
        let config = setup
            .config()
            .sentinel_password("sentinel-secret")
            .connect_timeout(Duration::from_secs(5));
        Client::connect(&config).await.unwrap();

        // Without it, or with a wrong one, every sentinel refuses: that is
        // said at once, as an Auth error.
        for config in [setup.config(), setup.config().sentinel_password("wrong")] {
            let started = Instant::now();
            let e = Client::connect(&config).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Auth, "{e}");
            assert!(e.to_string().contains("sentinel_password"), "{e}");
            assert!(started.elapsed() < Duration::from_secs(5));
        }
    });
}

#[test]
fn what_cannot_find_a_primary_says_why() {
    run(None, |setup| async move {
        // A master no sentinel monitors.
        let addrs = setup.addrs();
        let addrs: Vec<&str> = addrs.iter().map(String::as_str).collect();
        let e = Client::connect(&Config::new().sentinels("nobody", &addrs))
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Connect, "{e}");
        assert!(e.to_string().contains("no sentinel monitors"), "{e}");

        // A server given as a sentinel, and a port nobody listens on.
        let (_closed, dead) = crate::server::closed_port();
        let not_a_sentinel = format!("127.0.0.1:{}", setup.primary);
        let dead = format!("127.0.0.1:{dead}");
        let config = Config::new()
            .sentinels(MASTER, &[&not_a_sentinel, &dead])
            .connect_timeout(Duration::from_secs(1));
        let started = Instant::now();
        let e = Client::connect(&config).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Connect, "{e}");
        let text = e.to_string();
        assert!(text.contains("is not a sentinel"), "{text}");
        assert!(text.contains(&dead), "{text}");
        assert!(started.elapsed() < Duration::from_secs(5));

        // The good sentinel behind them is found.
        let config = Config::new()
            .sentinels(MASTER, &[&dead, &not_a_sentinel, addrs[1]])
            .connect_timeout(Duration::from_secs(5));
        let client = Client::connect(&config).await.unwrap();
        assert_eq!(port_of(&client).await, setup.primary);

        // Addresses that cannot be read, and no sentinel at all.
        for config in [
            Config::new().sentinels(MASTER, &["127.0.0.1:0"]),
            Config::new().sentinels(MASTER, &[]),
            Config::new().sentinels("", &addrs),
        ] {
            let e = Client::connect(&config).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Config, "{e}");
        }
        #[cfg(feature = "cluster")]
        {
            let e = giong_redis::Cluster::connect(&[setup.config()])
                .await
                .unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Config, "{e}");
        }
    });
}

#[test]
fn a_server_named_that_is_no_longer_the_primary_is_not_used() {
    run(None, |setup| async move {
        // The primary turned into a replica behind the sentinels' back, as
        // in the moments of a failover: they still name it, and connecting
        // keeps asking, and then says why, rather than use a replica.
        let old = direct(plain(setup.primary)).await;
        old.query::<()>(&cmd("REPLICAOF").arg("127.0.0.1").arg(setup.replica))
            .await
            .unwrap();
        let config = setup.config().connect_timeout(Duration::from_secs(2));
        let e = Client::connect(&config).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Connect, "{e}");
        assert!(e.to_string().contains("not the primary"), "{e}");
    });
}

#[test]
fn cancelled_connects_leave_nothing_behind() {
    run(None, |setup| async move {
        let config = setup.config();
        for micros in [1, 50, 200, 1_000, 3_000] {
            let _ =
                giong::time::timeout(Duration::from_micros(micros), Client::connect(&config)).await;
        }
        let client = Client::connect(&config).await.unwrap();
        client.set(key("after-cancel"), 1).await.unwrap();
        // No connection was left open to the sentinels by the cancelled
        // searches (the sentinels' own links and these tests' aside).
        let s = direct(plain(setup.sentinels[0])).await;
        wait_until("the cancelled connections to close", || async {
            let list: String = s.query(&cmd("CLIENT").arg("LIST")).await.unwrap();
            !list.lines().any(|l| {
                l.contains("cmd=hello") || l.contains("cmd=sentinel|get-master-addr-by-name")
            })
        })
        .await;
    });
}
