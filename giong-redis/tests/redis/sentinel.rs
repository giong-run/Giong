//! `Config::sentinels` against real sentinels: a primary, a replica and
//! three sentinels for each test, started from the same `redis-server` as
//! the other tests (`--sentinel`) and killed at its end.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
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

/// What starts a server on `port`, a replica of the one on `replica_of`.
fn server_args(dir: &Path, port: u16, replica_of: Option<u16>) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    for a in ["--port", &port.to_string(), "--bind", "127.0.0.1"] {
        args.push(a.into());
    }
    for a in ["--save", "", "--appendonly", "no"] {
        args.push(a.into());
    }
    args.push("--dir".into());
    args.push(dir.into());
    args.push("--dbfilename".into());
    args.push(format!("dump-{port}.rdb").into());
    if let Some(of) = replica_of {
        for a in ["--replicaof", "127.0.0.1", &of.to_string()] {
            args.push(a.into());
        }
    }
    args
}

impl Setup {
    /// Two servers that know nothing of each other, and no sentinel.
    async fn two_primaries() -> Setup {
        let bin = crate::server::find_bin().expect("redis-server");
        let dir = crate::server::new_dir("giong-rs");
        let primary = free_port(&[]);
        let mut setup = Setup {
            primary,
            replica: free_port(&[primary]),
            sentinels: Vec::new(),
            pids: Vec::new(),
            dir: dir.clone(),
        };
        for port in [setup.primary, setup.replica] {
            let log = dir.join(format!("{port}.log"));
            let pid = spawn(&bin, &log, &server_args(&dir, port, None));
            setup.pids.push(pid);
            crate::nodes::assert_ours(&direct(plain(port)).await, pid).await;
        }
        setup
    }

    /// A primary and its replica, watched by three sentinels (quorum 2),
    /// which ask for `sentinel_password` when given one.
    async fn start(sentinel_password: Option<&str>) -> Setup {
        let bin = crate::server::find_bin().expect("redis-server");
        let dir = crate::server::new_dir("giong-rs");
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
        let pid = spawn(
            &bin,
            &dir.join(format!("{}.log", setup.primary)),
            &server_args(&dir, setup.primary, None),
        );
        setup.pids.push(pid);
        let pid = spawn(
            &bin,
            &dir.join(format!("{}.log", setup.replica)),
            &server_args(&dir, setup.replica, Some(setup.primary)),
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

/// A sentinel played by threads.
struct Scripted {
    addr: String,
    /// What is sent here goes to the subscriber as a `+switch-master` event.
    /// Once this is dropped, each subscription ends as soon as it stands.
    events: mpsc::Sender<String>,
    says: Arc<Says>,
}

/// What a scripted sentinel answers.
struct Says {
    primary: AtomicU16,
    /// Of its configuration, for `SENTINEL MASTER`; one that does not allow
    /// that to the client has none.
    epoch: Option<AtomicU64>,
    /// The primary from the first subscription on.
    after: u16,
    /// Connections made to it.
    connects: AtomicUsize,
    subscribed: AtomicBool,
    /// It cannot be reached.
    gone: AtomicBool,
    /// It cannot be from its next answer on.
    leaves: AtomicBool,
    /// Questions it was asked since the first subscription.
    asked: AtomicUsize,
    /// It takes questions and answers none for now.
    silent: AtomicBool,
    /// It takes questions for its epoch, and answers none for now.
    ponders: AtomicBool,
    /// It names the primary by its host name.
    by_name: AtomicBool,
}

/// A sentinel that names `before` as the primary until a client asks to
/// subscribe, then `after`, and announces nothing by itself. `epoch` is that
/// of its configuration at first.
fn scripted_sentinel(before: u16, after: u16, epoch: Option<u64>) -> Scripted {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let says = Arc::new(Says {
        primary: AtomicU16::new(before),
        epoch: epoch.map(AtomicU64::new),
        after,
        connects: AtomicUsize::new(0),
        subscribed: AtomicBool::new(false),
        gone: AtomicBool::new(false),
        leaves: AtomicBool::new(false),
        asked: AtomicUsize::new(0),
        silent: AtomicBool::new(false),
        ponders: AtomicBool::new(false),
        by_name: AtomicBool::new(false),
    });
    let (tx, events) = mpsc::channel();
    let events = Arc::new(Mutex::new(events));
    let shared = says.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (says, events) = (shared.clone(), events.clone());
            says.connects.fetch_add(1, Ordering::SeqCst);
            if says.gone.load(Ordering::SeqCst) {
                continue;
            }
            std::thread::spawn(move || {
                let _ = play_sentinel(stream?, &says, &events);
                Ok::<_, std::io::Error>(())
            });
        }
    });
    Scripted {
        addr,
        events: tx,
        says,
    }
}

fn play_sentinel(
    mut stream: TcpStream,
    says: &Says,
    events: &Mutex<mpsc::Receiver<String>>,
) -> std::io::Result<()> {
    let bulk = |s: &str| format!("${}\r\n{s}\r\n", s.len());
    let failed_over = || {
        if let Some(epoch) = &says.epoch {
            epoch.fetch_add(1, Ordering::SeqCst);
        }
    };
    let mut seen = String::new();
    let mut buf = [0; 4096];
    loop {
        // A command is whole with its `*N` line and two lines per argument.
        let lines: Vec<&str> = seen.split_inclusive("\r\n").collect();
        let args = lines.first().and_then(|l| l.trim_end().strip_prefix('*'));
        let size = args.map_or(1, |n| 1 + 2 * n.parse::<usize>().unwrap());
        if lines.len() < size || !lines[size - 1].ends_with('\n') {
            let n = stream.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            seen.push_str(std::str::from_utf8(&buf[..n]).unwrap());
            continue;
        }
        let command: Vec<String> = (2..size)
            .step_by(2)
            .map(|i| lines[i].trim_end().to_ascii_uppercase())
            .collect();
        seen = lines[size..].concat();
        match (command[0].as_str(), command.get(1).map(String::as_str)) {
            ("HELLO", _) => {
                let mode = [bulk("mode"), bulk("sentinel")].concat();
                stream.write_all(format!("%1\r\n{mode}").as_bytes())?;
            }
            ("SENTINEL", Some("MASTER")) => {
                while says.ponders.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let answer = says.epoch.as_ref().map(|epoch| {
                    let epoch = epoch.load(Ordering::SeqCst).to_string();
                    let fields = [bulk("config-epoch"), bulk(&epoch)].concat();
                    let name = [bulk("name"), bulk(MASTER)].concat();
                    format!("%2\r\n{name}{fields}")
                });
                let refused = || "-NOPERM no permission to run it\r\n".into();
                stream.write_all(answer.unwrap_or_else(refused).as_bytes())?;
            }
            ("SENTINEL", _) => {
                let port = says.primary.load(Ordering::SeqCst).to_string();
                let host = match says.by_name.load(Ordering::SeqCst) {
                    true => "localhost",
                    false => "127.0.0.1",
                };
                let at = [bulk(host), bulk(&port)].concat();
                // Counted before the answer: that lets the pool open its first
                // connection and subscribe, and this question came before.
                if says.subscribed.load(Ordering::SeqCst) {
                    says.asked.fetch_add(1, Ordering::SeqCst);
                }
                while says.silent.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                if says.leaves.load(Ordering::SeqCst) {
                    says.gone.store(true, Ordering::SeqCst);
                }
                stream.write_all(format!("*2\r\n{at}").as_bytes())?;
            }
            ("SUBSCRIBE", _) => {
                if !says.subscribed.swap(true, Ordering::SeqCst)
                    && says.primary.swap(says.after, Ordering::SeqCst) != says.after
                {
                    failed_over();
                }
                let done = [bulk("subscribe"), bulk("+switch-master")].concat();
                stream.write_all(format!(">3\r\n{done}:1\r\n").as_bytes())?;
                stream.set_read_timeout(Some(Duration::from_millis(1)))?;
                loop {
                    let next = events.lock().unwrap().try_recv();
                    let event = match next {
                        Ok(event) => event,
                        Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                        // An event goes to whoever still listens.
                        Err(mpsc::TryRecvError::Empty) => match stream.peek(&mut buf) {
                            Ok(0) => return Ok(()),
                            _ => continue,
                        },
                    };
                    failed_over();
                    let event = [bulk("message"), bulk("+switch-master"), bulk(&event)].concat();
                    stream.write_all(format!(">3\r\n{event}").as_bytes())?;
                }
            }
            _ => stream.write_all(b"+OK\r\n")?,
        }
    }
}

/// Waits until `what` holds, for as long as only a hang can take.
async fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !holds() {
        assert!(Instant::now() < deadline, "never: {what}");
        giong::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Waits until the pool goes to the primary at `port`.
async fn moves(pool: &Pool, port: u16) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while port_of(&pool.take().await.unwrap()).await != port {
        assert!(Instant::now() < deadline, "the pool stayed where it was");
        giong::time::sleep(Duration::from_millis(1)).await;
    }
}

/// `sentinel`, which the pool's watch listens to and nobody else has asked
/// since, announces a failover from `old` to `new`; the watch knows of it once
/// this returns.
async fn fails_over(sentinel: &Scripted, old: u16, new: u16) {
    let Scripted { says, events, .. } = sentinel;
    until("the watch asks the sentinel", || {
        says.asked.load(Ordering::SeqCst) == 1
    })
    .await;
    says.primary.store(new, Ordering::SeqCst);
    events
        .send(format!("{MASTER} 127.0.0.1 {old} 127.0.0.1 {new}"))
        .unwrap();
    // Asked again, for the epoch.
    until("the watch asks for the epoch", || {
        says.asked.load(Ordering::SeqCst) == 2
    })
    .await;
}

/// The primary changes after the pool's first connection was opened and
/// before its watch has subscribed: no event tells of it, and the old
/// primary goes on taking commands.
#[test]
fn a_failover_before_the_watch_has_subscribed_is_seen() {
    if !crate::nodes::have_redis() {
        return;
    }
    giong::block_on(async {
        let setup = Setup::two_primaries().await;
        let (old, new) = (setup.primary, setup.replica);
        let Scripted { addr, events, .. } = scripted_sentinel(old, new, Some(1));
        let pool = Pool::new(Config::new().sentinels(MASTER, &[&addr]), 1);
        let conn = pool.take().await.unwrap();
        assert_eq!(port_of(&conn).await, old);
        drop(conn);
        let moves = |to: u16| {
            let pool = pool.clone();
            async move {
                let deadline = Instant::now() + Duration::from_secs(5);
                while port_of(&pool.take().await.unwrap()).await != to {
                    assert!(Instant::now() < deadline, "the pool stayed where it was");
                    giong::time::sleep(Duration::from_millis(10)).await;
                }
            }
        };
        moves(new).await;
        assert_eq!(pool.stats().opened, 2);

        // An event that tells of the primary the pool has already gone to
        // costs no connection, open in the pool or taken.
        let same = format!("{MASTER} 127.0.0.1 {old} 127.0.0.1 {new}");
        for taken in [false, true] {
            let conn = pool.take().await.unwrap();
            let held = taken.then_some(conn);
            events.send(same.clone()).unwrap();
            giong::time::sleep(Duration::from_millis(100)).await;
            drop(held);
            assert_eq!(port_of(&pool.take().await.unwrap()).await, new);
            assert_eq!(pool.stats().opened, 2, "taken: {taken}");
        }
        // One about another master is not for this pool, and one back is.
        let other = format!("another-{same}");
        events.send(other).unwrap();
        events
            .send(format!("{MASTER} 127.0.0.1 {new} 127.0.0.1 {old}"))
            .unwrap();
        let back = async {
            while pool.take().await.map(|c| c.is_closed()).is_ok() && pool.stats().opened == 2 {
                giong::time::sleep(Duration::from_millis(10)).await;
            }
        };
        giong::time::timeout(Duration::from_secs(5), back)
            .await
            .expect("the pool kept its connection");
    });
}

/// The watch goes from a sentinel that announced a failover to one that has
/// not heard of it: that one names the old primary, which is still up, and
/// must not take the pool back there. Whether the sentinels tell the epoch of
/// their configuration or not, and whether it is one failover behind or knows
/// of some that the first one had not heard of either; and what that sentinel
/// announces is news, when it is the only one left to listen to.
#[test]
fn a_sentinel_that_is_behind_does_not_take_the_pool_back() {
    if !crate::nodes::have_redis() {
        return;
    }
    for (epoch, behind_at) in [(Some(1), Some(1)), (Some(1), Some(5)), (None, None)] {
        giong::block_on(async {
            let setup = Setup::two_primaries().await;
            let (old, new) = (setup.primary, setup.replica);
            let first = scripted_sentinel(old, old, epoch);
            let behind = scripted_sentinel(old, old, behind_at);
            // Until the first one is gone: the watch knows of the failover from
            // that one alone.
            behind.says.gone.store(true, Ordering::SeqCst);
            let sentinels = [first.addr.as_str(), behind.addr.as_str()];
            let pool = Pool::new(Config::new().sentinels(MASTER, &sentinels), 2);
            // Taken before the failover, and given back after it.
            let held = pool.take().await.unwrap();
            assert_eq!(port_of(&held).await, old);
            if let (Some(epoch), Some(at)) = (&first.says.epoch, behind_at) {
                until("the watch asks the first", || {
                    first.says.asked.load(Ordering::SeqCst) == 1
                })
                .await;
                // The failover it announces is the one after `at`, whatever
                // the watch knows.
                epoch.store(at, Ordering::SeqCst);
            }
            fails_over(&first, old, new).await;
            assert_eq!(port_of(&pool.take().await.unwrap()).await, new);
            assert_eq!(pool.stats().opened, 2);

            // The first one goes, and the second one is there.
            first.says.gone.store(true, Ordering::SeqCst);
            drop(first.events);
            behind.says.gone.store(false, Ordering::SeqCst);
            until("the watch asks the second", || {
                behind.says.asked.load(Ordering::SeqCst) >= 1
            })
            .await;
            // For what the pool makes of the answer.
            giong::time::sleep(Duration::from_millis(100)).await;
            drop(held);
            for _ in 0..4 {
                assert_eq!(
                    port_of(&pool.take().await.unwrap()).await,
                    new,
                    "{behind_at:?}"
                );
            }
            assert_eq!(pool.stats().opened, 2, "{behind_at:?}");

            // A failover it announces is followed.
            behind
                .events
                .send(format!("{MASTER} 127.0.0.1 {new} 127.0.0.1 {old}"))
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while pool.stats().opened == 2 {
                assert!(Instant::now() < deadline, "the event was for nothing");
                drop(pool.take().await.unwrap());
                giong::time::sleep(Duration::from_millis(1)).await;
            }
        });
    }
}

/// The sentinel that the pool asked first says nothing of a failover, though
/// its connections stay open: it is frozen, or in Redis' TILT mode after a slow
/// disk held it up. Another one announces it, whether they tell the epoch of
/// their configuration or not.
#[test]
fn a_failover_is_heard_from_any_sentinel() {
    if !crate::nodes::have_redis() {
        return;
    }
    for epoch in [Some(1), None] {
        giong::block_on(async {
            let setup = Setup::two_primaries().await;
            let (old, new) = (setup.primary, setup.replica);
            let silent = scripted_sentinel(old, old, epoch);
            let other = scripted_sentinel(old, old, epoch);
            let sentinels = [silent.addr.as_str(), other.addr.as_str()];
            let pool = Pool::new(Config::new().sentinels(MASTER, &sentinels), 1);
            assert_eq!(port_of(&pool.take().await.unwrap()).await, old);
            fails_over(&other, old, new).await;
            assert_eq!(port_of(&pool.take().await.unwrap()).await, new);
            assert_eq!(silent.says.primary.load(Ordering::SeqCst), old);

            // The silent one wakes, and announces what is known by now: that
            // costs no connection.
            silent.says.primary.store(new, Ordering::SeqCst);
            let asked = silent.says.asked.load(Ordering::SeqCst);
            silent
                .events
                .send(format!("{MASTER} 127.0.0.1 {old} 127.0.0.1 {new}"))
                .unwrap();
            until("the watch asks what the silent one knows", || {
                silent.says.asked.load(Ordering::SeqCst) > asked
            })
            .await;
            giong::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(port_of(&pool.take().await.unwrap()).await, new);
            assert_eq!(pool.stats().opened, 2, "{epoch:?}");
        });
    }
}

/// The sentinel that named the primary to the pool's first connection cannot be
/// reached any more when the watch begins, which waits for no more than that
/// one attempt: the others are followed.
#[test]
fn the_others_are_followed_when_the_first_sentinel_is_gone_at_once() {
    if !crate::nodes::have_redis() {
        return;
    }
    giong::block_on(async {
        let setup = Setup::two_primaries().await;
        let (old, new) = (setup.primary, setup.replica);
        let first = scripted_sentinel(old, old, Some(1));
        let other = scripted_sentinel(old, old, Some(1));
        first.says.leaves.store(true, Ordering::SeqCst);
        let sentinels = [first.addr.as_str(), other.addr.as_str()];
        let pool = Pool::new(Config::new().sentinels(MASTER, &sentinels), 1);
        assert_eq!(port_of(&pool.take().await.unwrap()).await, old);
        fails_over(&other, old, new).await;
        assert_eq!(port_of(&pool.take().await.unwrap()).await, new);
        assert!(!first.says.subscribed.load(Ordering::SeqCst));
    });
}

/// A sentinel that lags announces a failover after another one has announced
/// that and the next, which went back: the pool stays where the newest
/// configuration has the primary.
#[test]
fn a_failover_announced_late_does_not_take_the_pool_back() {
    if !crate::nodes::have_redis() {
        return;
    }
    giong::block_on(async {
        let setup = Setup::two_primaries().await;
        let (old, new) = (setup.primary, setup.replica);
        let first = scripted_sentinel(old, old, Some(1));
        let lags = scripted_sentinel(old, old, Some(1));
        let sentinels = [first.addr.as_str(), lags.addr.as_str()];
        let pool = Pool::new(Config::new().sentinels(MASTER, &sentinels), 1);
        assert_eq!(port_of(&pool.take().await.unwrap()).await, old);
        until("the watch asks the one that lags", || {
            lags.says.asked.load(Ordering::SeqCst) == 1
        })
        .await;
        fails_over(&first, old, new).await;
        assert_eq!(port_of(&pool.take().await.unwrap()).await, new);
        // The pool's new connection asked it too.
        let asked = first.says.asked.load(Ordering::SeqCst);
        first.says.primary.store(old, Ordering::SeqCst);
        first
            .events
            .send(format!("{MASTER} 127.0.0.1 {new} 127.0.0.1 {old}"))
            .unwrap();
        until("the watch asks for the epoch again", || {
            first.says.asked.load(Ordering::SeqCst) > asked
        })
        .await;
        assert_eq!(port_of(&pool.take().await.unwrap()).await, old);
        let opened = pool.stats().opened;

        lags.says.primary.store(new, Ordering::SeqCst);
        lags.events
            .send(format!("{MASTER} 127.0.0.1 {old} 127.0.0.1 {new}"))
            .unwrap();
        until("the watch asks what the late one knows", || {
            lags.says.asked.load(Ordering::SeqCst) >= 2
        })
        .await;
        // For what the pool makes of the answer.
        giong::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(port_of(&pool.take().await.unwrap()).await, old);
        assert_eq!(pool.stats().opened, opened);
    });
}

/// An event does not tell the epoch of the failover, and the sentinel that
/// sent it takes its time to answer. Meanwhile another one can be reached: it
/// has not heard of that failover, and its epoch is higher than all that the
/// watch knows of so far. It must not take the pool back.
#[test]
fn a_failover_whose_epoch_is_not_known_yet_is_not_taken_back() {
    if !crate::nodes::have_redis() {
        return;
    }
    giong::block_on(async {
        let setup = Setup::two_primaries().await;
        let (old, new) = (setup.primary, setup.replica);
        let first = scripted_sentinel(old, old, Some(1));
        let behind = scripted_sentinel(old, old, Some(5));
        behind.says.gone.store(true, Ordering::SeqCst);
        let sentinels = [first.addr.as_str(), behind.addr.as_str()];
        let pool = Pool::new(Config::new().sentinels(MASTER, &sentinels), 1);
        assert_eq!(port_of(&pool.take().await.unwrap()).await, old);
        until("the watch asks the first", || {
            first.says.asked.load(Ordering::SeqCst) == 1
        })
        .await;
        // The failover it announces is the one after 5.
        first
            .says
            .epoch
            .as_ref()
            .unwrap()
            .store(5, Ordering::SeqCst);
        first.says.ponders.store(true, Ordering::SeqCst);
        first.says.primary.store(new, Ordering::SeqCst);
        first
            .events
            .send(format!("{MASTER} 127.0.0.1 {old} 127.0.0.1 {new}"))
            .unwrap();
        moves(&pool, new).await;
        assert_eq!(pool.stats().opened, 2);

        behind.says.gone.store(false, Ordering::SeqCst);
        until("the watch asks the one that is behind", || {
            behind.says.asked.load(Ordering::SeqCst) == 1
        })
        .await;
        for ponders in [true, false] {
            first.says.ponders.store(ponders, Ordering::SeqCst);
            // For what the pool makes of the answers.
            giong::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(port_of(&pool.take().await.unwrap()).await, new, "{ponders}");
            assert_eq!(pool.stats().opened, 2, "{ponders}");
        }
        // At first, for the epoch, and by the pool's new connection: known to
        // be ahead now, it is not asked again.
        assert_eq!(first.says.asked.load(Ordering::SeqCst), 3);
    });
}

/// The answer of another sentinel that had to wait for the epoch of an
/// announced failover is newer than that failover: it counts as soon as the
/// epoch is known, wherever the two are in the list, with nothing else
/// happening that would have the watch look again.
#[test]
fn an_answer_that_waited_for_an_epoch_counts() {
    if !crate::nodes::have_redis() {
        return;
    }
    for announcer in [0, 1] {
        giong::block_on(async {
            let setup = Setup::two_primaries().await;
            let (old, new) = (setup.primary, setup.replica);
            let first = scripted_sentinel(old, old, Some(1));
            // It knows of a later failover, back to `old`.
            let ahead = scripted_sentinel(old, old, Some(5));
            ahead.says.gone.store(true, Ordering::SeqCst);
            let mut sentinels = [first.addr.as_str(), ahead.addr.as_str()];
            sentinels.rotate_right(announcer);
            let pool = Pool::new(Config::new().sentinels(MASTER, &sentinels), 1);
            assert_eq!(port_of(&pool.take().await.unwrap()).await, old);
            until("the watch asks the first", || {
                first.says.asked.load(Ordering::SeqCst) == 1
            })
            .await;
            first.says.ponders.store(true, Ordering::SeqCst);
            first.says.primary.store(new, Ordering::SeqCst);
            first
                .events
                .send(format!("{MASTER} 127.0.0.1 {old} 127.0.0.1 {new}"))
                .unwrap();
            moves(&pool, new).await;

            ahead.says.gone.store(false, Ordering::SeqCst);
            until("the watch asks the one that is ahead", || {
                ahead.says.asked.load(Ordering::SeqCst) == 1
            })
            .await;
            // For the answer to be there, and wait.
            giong::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(port_of(&pool.take().await.unwrap()).await, new);
            first.says.ponders.store(false, Ordering::SeqCst);
            moves(&pool, old).await;
            assert_eq!(pool.stats().opened, 3, "announcer {announcer}");
        });
    }
}

/// The primary changes again before the sentinel that announced a failover has
/// answered what its epoch is, and no event tells of that: the answer does.
#[test]
fn an_answer_that_is_ahead_of_the_event_is_believed() {
    if !crate::nodes::have_redis() {
        return;
    }
    for epoch in [Some(1), None] {
        giong::block_on(async {
            let setup = Setup::two_primaries().await;
            let (old, new) = (setup.primary, setup.replica);
            let Scripted { addr, events, says } = scripted_sentinel(old, old, epoch);
            let pool = Pool::new(Config::new().sentinels(MASTER, &[&addr]), 1);
            assert_eq!(port_of(&pool.take().await.unwrap()).await, old);
            until("the watch asks the sentinel", || {
                says.asked.load(Ordering::SeqCst) == 1
            })
            .await;
            says.ponders.store(true, Ordering::SeqCst);
            says.primary.store(new, Ordering::SeqCst);
            events
                .send(format!("{MASTER} 127.0.0.1 {old} 127.0.0.1 {new}"))
                .unwrap();
            moves(&pool, new).await;
            assert_eq!(pool.stats().opened, 2);

            says.primary.store(old, Ordering::SeqCst);
            if let Some(epoch) = &says.epoch {
                epoch.fetch_add(1, Ordering::SeqCst);
            }
            says.ponders.store(false, Ordering::SeqCst);
            moves(&pool, old).await;
            assert_eq!(pool.stats().opened, 3);
        });
    }
}

/// Two sentinels that do not tell the epoch of their configuration name
/// different primaries. The one that the pool's first connection asked is
/// believed: the other one is listened to from the start as well, and does not
/// take the pool away.
#[test]
fn a_sentinel_that_disagrees_from_the_start_does_not_move_the_pool() {
    if !crate::nodes::have_redis() {
        return;
    }
    giong::block_on(async {
        let setup = Setup::two_primaries().await;
        let first = scripted_sentinel(setup.primary, setup.primary, None);
        let other = scripted_sentinel(setup.replica, setup.replica, None);
        let sentinels = [first.addr.as_str(), other.addr.as_str()];
        let pool = Pool::new(Config::new().sentinels(MASTER, &sentinels), 1);
        assert_eq!(port_of(&pool.take().await.unwrap()).await, setup.primary);
        until("the watch asks the other one", || {
            other.says.asked.load(Ordering::SeqCst) == 1
        })
        .await;
        // For what the pool makes of the answer.
        giong::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(port_of(&pool.take().await.unwrap()).await, setup.primary);
        assert_eq!(pool.stats().opened, 1);
    });
}

/// A sentinel that is behind, being cut off from the others, does not hear of
/// the next failover either. The watch leaves it for one that does, whether
/// that one was away for a moment, for a while, or both of them were. And when
/// the one that is behind catches up, that may be without an event: the last
/// failover may have gone back to the primary it named all along.
#[test]
fn the_watch_does_not_stay_with_a_sentinel_that_is_behind() {
    if !crate::nodes::have_redis() {
        return;
    }
    for (both, tries, itself) in [
        (false, 0, false),
        (false, 3, false),
        (true, 3, false),
        (false, 3, true),
    ] {
        giong::block_on(async {
            let setup = Setup::two_primaries().await;
            let (old, new) = (setup.primary, setup.replica);
            let first = scripted_sentinel(old, old, Some(1));
            let behind = scripted_sentinel(old, old, Some(1));
            let sentinels = [first.addr.as_str(), behind.addr.as_str()];
            let pool = Pool::new(Config::new().sentinels(MASTER, &sentinels), 1);
            assert_eq!(port_of(&pool.take().await.unwrap()).await, old);
            fails_over(&first, old, new).await;
            // A connection that nothing but the watch gives up.
            assert_eq!(port_of(&pool.take().await.unwrap()).await, new);

            // It goes away, and there is another failover before it is back.
            let (first, events) = (first.says, first.events);
            first.gone.store(true, Ordering::SeqCst);
            behind.says.gone.store(both, Ordering::SeqCst);
            let connects = || first.connects.load(Ordering::SeqCst);
            let (before, since) = (connects(), Instant::now());
            drop(events);
            if !both {
                until("the watch asks the second", || {
                    behind.says.asked.load(Ordering::SeqCst) >= 1
                })
                .await;
            }
            until("the watch tries the first again", || {
                connects() >= before + tries
            })
            .await;
            // After 25 ms, 50 ms and 100 ms at the earliest.
            assert!(tries == 0 || since.elapsed() >= Duration::from_millis(170));
            let told = if itself { &behind.says } else { &first };
            told.primary.store(old, Ordering::SeqCst);
            told.epoch.as_ref().unwrap().store(9, Ordering::SeqCst);
            // The one that is behind is there first.
            behind.says.gone.store(false, Ordering::SeqCst);
            first.gone.store(itself, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(20);
            while port_of(&pool.take().await.unwrap()).await != old {
                assert!(
                    Instant::now() < deadline,
                    "the pool stayed where it was: {both}, {tries}, {itself}"
                );
                giong::time::sleep(Duration::from_millis(10)).await;
            }
        });
    }
}

/// The watch has gone from the first sentinel to the second, which announces a
/// failover that the first one does not hear of. The pool's next connection
/// asks the second one too, and does not go back to the old primary. Nor does it
/// when another connection was on its way there, having asked the first one
/// before the failover.
#[test]
fn a_new_connection_asks_the_sentinel_that_told_of_the_failover() {
    if !crate::nodes::have_redis() {
        return;
    }
    for on_its_way in [false, true] {
        giong::block_on(async {
            let setup = Setup::two_primaries().await;
            let (old, new) = (setup.primary, setup.replica);
            let first = scripted_sentinel(old, old, Some(1));
            let second = scripted_sentinel(old, old, Some(1));
            let sentinels = [first.addr.as_str(), second.addr.as_str()];
            // The first one may take its time.
            let config = Config::new()
                .sentinels(MASTER, &sentinels)
                .connect_timeout(Duration::from_secs(60));
            let pool = Pool::new(config, 3);
            let held = pool.take().await.unwrap();
            assert_eq!(port_of(&held).await, old);
            let asked = || first.says.asked.load(Ordering::SeqCst);
            until("the watch asks the first", || asked() == 1).await;
            // It knows no more than the first one, which stays the one to ask.
            until("the watch asks the second", || {
                second.says.asked.load(Ordering::SeqCst) == 1
            })
            .await;
            giong::time::sleep(Duration::from_millis(50)).await;
            let late = on_its_way.then(|| {
                first.says.silent.store(true, Ordering::SeqCst);
                let pool = pool.clone();
                giong::spawn(async move { port_of(&pool.take().await.unwrap()).await })
            });
            until("the late one asks the first", || {
                asked() == 1 + usize::from(on_its_way)
            })
            .await;

            drop(first.events);
            fails_over(&second, old, new).await;
            first.says.silent.store(false, Ordering::SeqCst);
            if let Some(late) = late {
                assert_eq!(late.await.unwrap(), old);
            }
            let next = pool.take().await.unwrap();
            assert_eq!(port_of(&next).await, new, "{on_its_way}");
        });
    }
}

/// While no sentinel can be reached but one that is behind, a new connection
/// goes where that one says. The pool leaves it, and does not ask that sentinel
/// first again, once it has found one that is not behind.
#[test]
fn a_connection_to_the_old_primary_is_left_when_a_better_sentinel_is_back() {
    if !crate::nodes::have_redis() {
        return;
    }
    giong::block_on(async {
        let setup = Setup::two_primaries().await;
        let (old, new) = (setup.primary, setup.replica);
        let first = scripted_sentinel(old, old, Some(1));
        let behind = scripted_sentinel(old, old, Some(1));
        let sentinels = [first.addr.as_str(), behind.addr.as_str()];
        let pool = Pool::new(Config::new().sentinels(MASTER, &sentinels), 1);
        assert_eq!(port_of(&pool.take().await.unwrap()).await, old);
        fails_over(&first, old, new).await;
        first.says.gone.store(true, Ordering::SeqCst);
        drop(first.events);
        assert_eq!(port_of(&pool.take().await.unwrap()).await, old);

        first.says.gone.store(false, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(20);
        while port_of(&pool.take().await.unwrap()).await != new {
            assert!(Instant::now() < deadline, "the pool stayed where it was");
            giong::time::sleep(Duration::from_millis(10)).await;
        }
    });
}

/// A sentinel that ends every subscription as soon as it stands (behind a
/// proxy that cuts them, say) is not asked again and again without a pause.
#[test]
fn a_sentinel_that_ends_each_subscription_is_not_asked_in_a_loop() {
    if !crate::nodes::have_redis() {
        return;
    }
    giong::block_on(async {
        let setup = Setup::two_primaries().await;
        let Scripted { addr, events, says } =
            scripted_sentinel(setup.primary, setup.primary, Some(1));
        drop(events);
        let pool = Pool::new(Config::new().sentinels(MASTER, &[&addr]), 1);
        drop(pool.take().await.unwrap());
        giong::time::sleep(Duration::from_secs(1)).await;
        // One for the pool's connection and two in each round: with pauses
        // of 25, 50, 100 ms and so on that is 13 in a second. It was
        // hundreds.
        let connects = says.connects.load(Ordering::SeqCst);
        assert!((3..=30).contains(&connects), "{connects} connects");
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

/// The sentinels believe what is published on the primary's
/// `__sentinel__:hello` channel, so who may publish there names the server
/// they send everybody to, and no client can tell. What holds a pool to its
/// servers is the grant it is made under: refused, it logs in nowhere else.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_pool_goes_only_to_the_servers_of_the_grant_it_was_made_under() {
    use giong::grant::Grant;

    run(None, |setup| async move {
        // The sentinels come to see their new primary; the pool must not.
        let elsewhere = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = elsewhere.local_addr().unwrap().port();
        let logins = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = logins.clone();
        drop(giong::spawn(async move {
            while let Ok(stream) = elsewhere.accept().await {
                let seen = seen.clone();
                drop(giong::spawn(async move {
                    let sent = stream.recv().await.map(|b| b.to_vec()).unwrap_or_default();
                    if String::from_utf8_lossy(&sent).contains("of-the-operator") {
                        seen.set(seen.get() + 1);
                    }
                }));
            }
        }));
        let mut servers = Grant::builder("redis");
        for p in [setup.primary, setup.replica]
            .iter()
            .chain(&setup.sentinels)
        {
            servers = servers.connect(&format!("127.0.0.1:{p}"));
        }
        let config = setup.config().connect_timeout(Duration::from_secs(2));
        let config = config.user("default").password("of-the-operator");
        let servers = servers.build().unwrap();
        let pool = servers.scope(|| async { Pool::new(config, 2) }).await;
        let ping = cmd("PING");
        assert_eq!(pool.query::<String>(&ping).await.unwrap(), "PONG");
        // It hears of a new primary from the sentinel that its watch, which
        // starts with the first connection, is subscribed to.
        let mut watched = Vec::new();
        for &port in &setup.sentinels {
            watched.push(direct(plain(port)).await);
        }
        wait_until("the pool to watch a sentinel", || async {
            for sentinel in &watched {
                let list = sentinel.query::<String>(&cmd("CLIENT").arg("LIST")).await;
                if list.unwrap().contains(" sub=1 ") {
                    return true;
                }
            }
            false
        })
        .await;

        let nothing = Grant::builder("nothing").build().unwrap();
        let refused = nothing.scope(|| async {
            // In time the sentinels find that no server is there, and go
            // back: asked again until one connect fell in between.
            let deadline = Instant::now() + Duration::from_secs(60);
            for epoch in 1000.. {
                let hello = format!(
                    "127.0.0.1,{port},{:040},{epoch},{MASTER},127.0.0.1,{port},{epoch}",
                    1
                );
                let hello = cmd("PUBLISH").arg("__sentinel__:hello").arg(hello);
                let _ = pool.query::<i64>(&hello).await;
                match pool.query::<String>(&ping).await {
                    Err(e) if e.to_string().contains("GIONG-E0053") => return Ok(e),
                    got => assert!(
                        Instant::now() < deadline,
                        "the sentinels did not follow, or {} logins: {got:?}",
                        logins.get()
                    ),
                }
                giong::time::sleep(Duration::from_millis(20)).await;
            }
            Err(std::io::Error::other("not reached"))
        });
        let e = refused.await.unwrap();
        assert!(e.to_string().contains(&port.to_string()), "{e}");
        assert_eq!(logins.get(), 0, "logged in where the sentinels were sent");
    });
}

/// Asking again changes nothing about a refusal: where grants alone are in the
/// way, whether to the sentinels or to the primary they name, that is the
/// error, and with all sentinels heard it does not take the connect timeout.
#[cfg(feature = "unstable-grants")]
#[test]
fn what_a_grant_keeps_from_the_primary_is_said_at_once() {
    use giong::grant::{is_refusal, Grant};

    run(None, |setup| async move {
        let connect = async |asked: &[u16], granted: &[u16], within: Duration| {
            let mut grant = Grant::builder("some of them");
            for port in granted {
                grant = grant.connect(&format!("127.0.0.1:{port}"));
            }
            let asked: Vec<_> = asked.iter().map(|p| format!("127.0.0.1:{p}")).collect();
            let asked: Vec<_> = asked.iter().map(String::as_str).collect();
            let config = Config::new().sentinels(MASTER, &asked);
            let config = config.connect_timeout(within);
            let grant = grant.build().unwrap();
            let connected = grant.scope(|| async { Client::connect(&config).await.map(drop) });
            let soon = giong::time::timeout(Duration::from_secs(60), connected);
            soon.await.expect("asked again and again")
        };
        let long = Duration::from_secs(600);
        let all = &setup.sentinels[..];
        let e = connect(all, &[], long).await.unwrap_err();
        assert!(is_refusal(&e) && !e.is_transient(), "{e}");
        // The sentinels answer, and name a server that is not granted.
        let e = connect(all, all, long).await.unwrap_err();
        assert!(is_refusal(&e) && !e.is_transient(), "{e}");
        assert!(e.to_string().contains(&setup.primary.to_string()), "{e}");
        // One sentinel is enough.
        let granted = [all[2], setup.primary];
        connect(all, &granted, long).await.unwrap();

        // Another one that is out of reach may name one that is granted: the
        // refusal is in what is said of the sentinels once the time is up.
        let other = scripted_sentinel(setup.primary, setup.primary, None);
        other.says.gone.store(true, Ordering::SeqCst);
        let port = other.addr.rsplit(':').next().unwrap().parse().unwrap();
        let two = &[port, all[2]];
        connect(two, &[port, all[2], setup.primary], long)
            .await
            .unwrap();
        let e = connect(two, two, Duration::from_millis(300)).await;
        let e = e.unwrap_err();
        assert!(!is_refusal(&e) && e.is_transient(), "{e}");
        let named = format!("named 127.0.0.1:{} as the primary, but: ", setup.primary);
        assert!(e.to_string().contains(&named), "{e}");
        assert!(e.to_string().contains("GIONG-E0053"), "{e}");
        let behind = scripted_sentinel(9, 9, None);
        let behind = behind.addr.rsplit(':').next().unwrap().parse().unwrap();
        let says = other.says.clone();
        says.connects.store(0, Ordering::SeqCst);
        std::thread::spawn(move || {
            while says.connects.load(Ordering::SeqCst) < 2 {
                std::thread::sleep(Duration::from_millis(1));
            }
            says.gone.store(false, Ordering::SeqCst);
        });
        let granted = [behind, port, setup.primary];
        connect(&[behind, port], &granted, long).await.unwrap();
    });
}

/// A server that takes the connection and says nothing, as one does whose
/// machine is gone, is named in the error.
#[test]
fn a_primary_that_does_not_answer_is_named() {
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let silent = silent.local_addr().unwrap();
    let sentinel = scripted_sentinel(silent.port(), silent.port(), None);
    let config = Config::new().sentinels(MASTER, &[&sentinel.addr]);
    let config = config.connect_timeout(Duration::from_millis(300));
    let e = giong::block_on(Client::connect(&config)).map(drop);
    let e = e.unwrap_err().to_string();
    let named = format!("named {silent} as the primary, which has not answered yet");
    assert!(e.contains(&named), "{e}");

    // Of two that name one server which is not there, both have answered.
    let gone = |l: TcpListener| l.local_addr().unwrap();
    let gone = gone(TcpListener::bind("127.0.0.1:0").unwrap());
    let both = [(); 2].map(|()| scripted_sentinel(gone.port(), gone.port(), None));
    let config = config.sentinels(MASTER, &[&both[0].addr, &both[1].addr]);
    let config = config.connect_timeout(Duration::from_secs(1));
    let e = giong::block_on(Client::connect(&config)).map(drop);
    let e = e.unwrap_err().to_string();
    assert!(
        e.contains(&format!("named {gone} as the primary too")),
        "{e}"
    );
}

/// A secret goes only to the servers that it is bound to: where a sentinel
/// that is behind names another one, the next is asked.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_sentinel_that_names_a_server_without_the_secret_is_not_the_last() {
    use giong::grant::{is_refusal, secret, Grant, Secret};

    run(None, |setup| async move {
        // All of it, which keeps the servers running.
        let setup = setup;
        let other = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let other = other.local_addr().unwrap().port();
        let behind = scripted_sentinel(other, other, None);
        let right = scripted_sentinel(setup.primary, setup.primary, None);
        right.says.by_name.store(true, Ordering::SeqCst);
        let password = Secret::new("REDIS", b"any".to_vec());
        let grant = Grant::builder("one")
            .connect(&behind.addr)
            .connect(&right.addr)
            .connect(&format!("127.0.0.1:{other}"))
            .connect(&format!("localhost:{}", setup.primary))
            .secret(&password, &format!("localhost:{}", setup.primary));
        let connect = async |asked: &[&str]| {
            let password = secret("REDIS").unwrap();
            let config = Config::new().sentinels(MASTER, asked);
            let config = config.user("default").password_secret(password);
            Client::connect(&config).await.map(drop)
        };
        let work = || async {
            let e = connect(&[&behind.addr]).await.unwrap_err();
            assert!(is_refusal(&e), "{e}");
            assert!(e.to_string().contains("GIONG-E0054"), "{e}");
            connect(&[&behind.addr, &right.addr]).await.unwrap();
        };
        grant.build().unwrap().scope(work).await;
    });
}

/// A refusal goes to whose attempt it was. The tasks that waited for that
/// attempt make their own, whatever an attempt before it had failed with.
#[cfg(feature = "unstable-grants")]
#[test]
fn who_waits_through_a_refused_attempt_is_not_told_of_an_older_failure() {
    use giong::grant::{is_refusal, Grant};

    // Nobody listens on either, and only the first is granted.
    let ports = [(); 2].map(|()| TcpListener::bind("127.0.0.1:0").unwrap());
    let [down, other] = ports.map(|l| l.local_addr().unwrap().port());
    let sentinel = scripted_sentinel(down, other, None);
    giong::block_on(async {
        let grant = Grant::builder("the old primary")
            .connect(&sentinel.addr)
            .connect(&format!("127.0.0.1:{down}"));
        let config = Config::new()
            .sentinels(MASTER, &[&sentinel.addr])
            .connect_timeout(Duration::from_millis(300));
        let made = async { Pool::new(config, 4) };
        let pool = grant.build().unwrap().scope(|| made).await;
        let ping = async |pool: &Pool| pool.query::<String>(&cmd("PING")).await.unwrap_err();
        let e = ping(&pool).await;
        assert!(!is_refusal(&e) && e.is_transient(), "{e}");

        sentinel.says.primary.store(other, Ordering::SeqCst);
        // Longer than the pool waits after one failure.
        giong::time::sleep(Duration::from_millis(30)).await;
        let asks = (0..3).map(|_| {
            let pool = pool.clone();
            giong::spawn(async move { ping(&pool).await })
        });
        for asks in asks.collect::<Vec<_>>() {
            let e = asks.await.unwrap();
            assert!(is_refusal(&e) && !e.is_transient(), "{e}");
        }
    });
}
