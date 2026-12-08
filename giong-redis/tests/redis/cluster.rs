//! `Cluster` against real Redis Clusters (Linux: the nodes die with the
//! test through `PR_SET_PDEATHSIG`), each test with its own, started
//! from the same `redis-server` as the other tests and killed at its end.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use giong_redis::{cmd, Client, Cluster, Config, ErrorKind, Pipeline, Value};

use crate::key;

/// One `redis-server` of a test cluster.
struct Node {
    port: u16,
    pid: i32,
    id: String,
}

/// A cluster of primaries, each with `replicas` replicas, the slots split
/// evenly between the primaries.
struct TestCluster {
    nodes: Vec<Node>,
    primaries: usize,
    dir: PathBuf,
}

impl Drop for TestCluster {
    fn drop(&mut self) {
        for n in &self.nodes {
            kill(n.pid);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn kill(pid: i32) {
    if pid > 0 {
        // SAFETY: plain system calls on a child process the test started.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
    }
}

/// A port for a node: below the ephemeral range, with its cluster bus port
/// (`port + 10000`) free too.
fn node_port(taken: &[u16]) -> u16 {
    let low = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|r| r.split_whitespace().next()?.parse::<u16>().ok())
        .unwrap_or(32768);
    let to = low.saturating_sub(10_000).max(11_000);
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos()
        ^ std::process::id().wrapping_mul(2_654_435_761);
    loop {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let port = 10_000 + (seed % u32::from(to - 10_000)) as u16;
        let free = |p: u16| std::net::TcpListener::bind(("127.0.0.1", p)).is_ok();
        if !taken.contains(&port) && free(port) && free(port + 10_000) {
            return port;
        }
    }
}

fn launch(bin: &std::path::Path, dir: &std::path::Path, port: u16) -> i32 {
    let log = std::fs::File::create(dir.join(format!("{port}.log"))).unwrap();
    let mut cmd = Command::new(bin);
    cmd.args(["--port", &port.to_string()])
        .args(["--bind", "127.0.0.1"])
        .args(["--cluster-enabled", "yes"])
        .arg("--cluster-config-file")
        .arg(dir.join(format!("nodes-{port}.conf")))
        .args(["--cluster-node-timeout", "2000"])
        .arg("--dir")
        .arg(dir)
        .args(["--save", ""])
        .args(["--appendonly", "no"])
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log));
    let (tx, rx) = std::sync::mpsc::channel();
    // The node dies with the thread that started it, which waits for it.
    std::thread::spawn(move || {
        use std::os::unix::process::CommandExt;
        // SAFETY: prctl is async-signal-safe and touches only this process.
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let mut child = cmd.spawn().expect("start redis-server");
        tx.send(child.id()).unwrap();
        let _ = child.wait();
    });
    rx.recv().unwrap() as i32
}

fn config(port: u16) -> Config {
    Config::new().host("127.0.0.1").port(port)
}

async fn connect(port: u16) -> Client {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match Client::connect(&config(port)).await {
            Ok(c) => return c,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                giong::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("node {port} did not start: {e}"),
        }
    }
}

/// Polls `check` until it holds, for at most 30 s.
async fn wait_until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(30);
    while !check().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        giong::time::sleep(Duration::from_millis(100)).await;
    }
}

impl TestCluster {
    async fn start(primaries: usize, replicas: usize) -> TestCluster {
        let bin = crate::server::find_bin().expect("redis-server");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000_000;
        let dir = std::env::temp_dir().join(format!("giong-rc-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let total = primaries * (1 + replicas);
        let mut ports = Vec::new();
        for _ in 0..total {
            ports.push(node_port(&ports));
        }
        let mut tc = TestCluster {
            nodes: Vec::new(),
            primaries,
            dir: dir.clone(),
        };
        for &port in &ports {
            let pid = launch(&bin, &dir, port);
            tc.nodes.push(Node {
                port,
                pid,
                id: String::new(),
            });
        }
        let mut clients = Vec::new();
        for n in &mut tc.nodes {
            let c = connect(n.port).await;
            n.id = c.query(&cmd("CLUSTER").arg("MYID")).await.unwrap();
            clients.push(c);
        }
        // Slots and distinct config epochs for the primaries, then every
        // node meets the first.
        for (i, c) in clients.iter().take(primaries).enumerate() {
            let from = i * 16384 / primaries;
            let to = (i + 1) * 16384 / primaries;
            for chunk in (from..to).collect::<Vec<_>>().chunks(1024) {
                c.query::<()>(&cmd("CLUSTER").arg("ADDSLOTS").args(chunk.iter().copied()))
                    .await
                    .unwrap();
            }
            c.query::<()>(&cmd("CLUSTER").arg("SET-CONFIG-EPOCH").arg(i + 1))
                .await
                .unwrap();
        }
        for n in &tc.nodes[1..] {
            clients[0]
                .query::<()>(&cmd("CLUSTER").arg("MEET").arg("127.0.0.1").arg(n.port))
                .await
                .unwrap();
        }
        for c in &clients {
            wait_until("every node to know the others", || async {
                let nodes: String = c.query(&cmd("CLUSTER").arg("NODES")).await.unwrap();
                nodes.lines().count() == total
            })
            .await;
        }
        for r in 0..primaries * replicas {
            let primary = &tc.nodes[r % primaries].id;
            clients[primaries + r]
                .query::<()>(&cmd("CLUSTER").arg("REPLICATE").arg(primary))
                .await
                .unwrap();
        }
        for c in &clients {
            wait_until("the cluster to be ready on every node", || async {
                let info: String = c.query(&cmd("CLUSTER").arg("INFO")).await.unwrap();
                if !info.contains("cluster_state:ok") {
                    return false;
                }
                let slots: Vec<Value> = c.query(&cmd("CLUSTER").arg("SLOTS")).await.unwrap();
                slots.len() == primaries
                    && slots.iter().all(|r| match r {
                        Value::Array(r) => r.len() == 3 + replicas,
                        _ => false,
                    })
            })
            .await;
        }
        tc
    }

    fn seed(&self) -> Config {
        config(self.nodes[0].port)
    }

    /// The primary that serves `slot` now, as the first node sees it.
    async fn owner(&self, slot: u16) -> u16 {
        let c = connect(self.nodes[0].port).await;
        let slots: Vec<(i64, i64, (String, u16))> = c
            .query(&cmd("CLUSTER").arg("SLOTS"))
            .await
            .map(|v: Vec<Value>| {
                v.into_iter()
                    .map(|r| match r {
                        Value::Array(r) => {
                            let int = |v: &Value| match v {
                                Value::Int(i) => *i,
                                _ => panic!("{v:?}"),
                            };
                            let node = match &r[2] {
                                Value::Array(n) => (
                                    match &n[0] {
                                        Value::Bulk(b) => String::from_utf8(b.clone()).unwrap(),
                                        v => panic!("{v:?}"),
                                    },
                                    int(&n[1]) as u16,
                                ),
                                v => panic!("{v:?}"),
                            };
                            (int(&r[0]), int(&r[1]), node)
                        }
                        v => panic!("{v:?}"),
                    })
                    .collect()
            })
            .unwrap();
        slots
            .into_iter()
            .find(|(a, b, _)| (*a..=*b).contains(&i64::from(slot)))
            .map(|(_, _, (_, port))| port)
            .expect("an owner")
    }

    fn node(&self, port: u16) -> &Node {
        self.nodes.iter().find(|n| n.port == port).unwrap()
    }
}

/// Runs `f` against a new cluster, or skips the test without Redis.
fn run<F, Fut>(primaries: usize, replicas: usize, f: F)
where
    F: FnOnce(Rc<TestCluster>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    if crate::server::find_bin().is_none() {
        if std::env::var_os("GIONG_REDIS_REQUIRED").is_some_and(|v| v == "1") {
            panic!("GIONG_REDIS_REQUIRED=1 but redis-server was not found");
        }
        eprintln!("skipping: redis-server not found");
        return;
    }
    giong::block_on(async move {
        let tc = Rc::new(TestCluster::start(primaries, replicas).await);
        f(tc).await;
    });
}

async fn slot_of(c: &Client, key: &str) -> u16 {
    c.query(&cmd("CLUSTER").arg("KEYSLOT").arg(key))
        .await
        .unwrap()
}

#[test]
fn routes_every_key_to_its_node() {
    run(3, 0, |tc| async move {
        let cluster = Cluster::connect(&[tc.seed()]).await.unwrap();
        assert_eq!(cluster.primaries(), 3);
        let prefix = key("route");
        for i in 0..300 {
            cluster.set(format!("{prefix}:{i}"), i).await.unwrap();
        }
        for i in 0..300 {
            let v: Option<i64> = cluster.get(format!("{prefix}:{i}")).await.unwrap();
            assert_eq!(v, Some(i));
        }
        // Each key lives on the node that serves its slot: asked there
        // directly, the node has it.
        let any = connect(tc.nodes[0].port).await;
        for i in (0..300).step_by(37) {
            let k = format!("{prefix}:{i}");
            let owner = tc.owner(slot_of(&any, &k).await).await;
            let direct = connect(owner).await;
            let v: Option<i64> = direct.get(&k).await.unwrap();
            assert_eq!(v, Some(i));
        }
        let sizes: Vec<i64> = cluster.query_all(&cmd("DBSIZE")).await.unwrap();
        assert_eq!(sizes.len(), 3);
        assert_eq!(sizes.iter().sum::<i64>(), 300);
        assert!(sizes.iter().all(|&n| n > 0), "{sizes:?}");
    });
}

#[test]
fn commands_find_their_keys() {
    run(3, 0, |tc| async move {
        let cluster = Cluster::connect(&[tc.seed()]).await.unwrap();
        let tag = key("tag");
        let (a, b) = (format!("{{{tag}}}:a"), format!("{{{tag}}}:b"));
        cluster.set(&a, "1").await.unwrap();
        cluster.set(&b, "2").await.unwrap();
        assert_eq!(cluster.incr(&a, 5).await.unwrap(), 6);
        let both: Vec<Option<String>> = cluster.mget(&[&a, &b]).await.unwrap();
        assert_eq!(both, [Some("6".into()), Some("2".into())]);
        assert!(cluster.hset(key("h"), "f", "v").await.unwrap());
        cluster.ping().await.unwrap();
        cluster.publish("news", "hi").await.unwrap();
        // Keys found from the command table: scripts, streams, ranges.
        let n: i64 = cluster
            .query(
                &cmd("EVAL")
                    .arg("return redis.call('INCRBY', KEYS[1], ARGV[1])")
                    .arg(1)
                    .arg(key("script"))
                    .arg(7),
            )
            .await
            .unwrap();
        assert_eq!(n, 7);
        let stream = key("stream");
        let _: String = cluster
            .query(&cmd("XADD").arg(&stream).arg("*").arg("f").arg("v"))
            .await
            .unwrap();
        let read: Value = cluster
            .query(
                &cmd("XREAD")
                    .arg("COUNT")
                    .arg(1)
                    .arg("STREAMS")
                    .arg(&stream)
                    .arg(0),
            )
            .await
            .unwrap();
        assert!(matches!(read, Value::Map(_) | Value::Array(_)), "{read:?}");
        let _: () = cluster
            .query(&cmd("MSET").arg(&a).arg("x").arg(&b).arg("y"))
            .await
            .unwrap();
        let enc: String = cluster
            .query(&cmd("OBJECT").arg("ENCODING").arg(&a))
            .await
            .unwrap();
        assert!(!enc.is_empty());
        // Keys in different slots: refused before sending.
        let (x, y) = (key("x"), key("y"));
        let any = connect(tc.nodes[0].port).await;
        assert_ne!(slot_of(&any, &x).await, slot_of(&any, &y).await);
        let e = cluster.mget::<Value>(&[&x, &y]).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::CrossSlot, "{e}");
        assert!(e.to_string().contains("GIONG-E3212"), "{e}");
        let e = cluster
            .query::<()>(&cmd("MSET").arg(&x).arg(1).arg(&y).arg(2))
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::CrossSlot);
        // What would change the shared connections is refused.
        for c in [
            cmd("READONLY"),
            cmd("ASKING"),
            cmd("MULTI"),
            cmd("SELECT").arg(1),
        ] {
            let e = cluster.query::<()>(&c).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Command, "{e}");
        }
    });
}

#[test]
fn pipelines_span_nodes_and_keep_order() {
    run(3, 0, |tc| async move {
        let cluster = Cluster::connect(&[tc.seed()]).await.unwrap();
        let prefix = key("pipe");
        let mut set = Pipeline::new();
        for i in 0..50 {
            set = set.add(cmd("SET").arg(format!("{prefix}:{i}")).arg(i));
        }
        let _: Vec<Value> = cluster.pipeline(&set).await.unwrap();
        let mut get = Pipeline::new().add(cmd("PING"));
        for i in 0..50 {
            get = get.add(cmd("GET").arg(format!("{prefix}:{i}")));
        }
        let replies: Vec<Value> = cluster.pipeline(&get).await.unwrap();
        assert_eq!(replies.len(), 51);
        assert_eq!(replies[0], Value::Status("PONG".into()));
        for (i, r) in replies[1..].iter().enumerate() {
            assert_eq!(*r, Value::Bulk(i.to_string().into_bytes()));
        }
        // A command's error stays in its place.
        let mixed: Vec<Value> = cluster
            .pipeline(
                &Pipeline::new()
                    .add(cmd("GET").arg(format!("{prefix}:1")))
                    .add(cmd("HGET").arg(format!("{prefix}:2")).arg("f"))
                    .add(cmd("GET").arg(format!("{prefix}:3"))),
            )
            .await
            .unwrap();
        assert!(matches!(&mixed[1], Value::Error(e) if e.code() == "WRONGTYPE"));
        assert_eq!(mixed[2], Value::Bulk(b"3".to_vec()));
        // Atomic within one slot; refused across slots.
        let tag = key("tx");
        let (n, m): (i64, i64) = cluster
            .pipeline(
                &Pipeline::new()
                    .add(cmd("INCR").arg(format!("{{{tag}}}:n")))
                    .add(cmd("INCRBY").arg(format!("{{{tag}}}:m")).arg(2))
                    .atomic(),
            )
            .await
            .unwrap();
        assert_eq!((n, m), (1, 2));
        let e = cluster
            .pipeline::<Value>(
                &Pipeline::new()
                    .add(cmd("INCR").arg(key("p")))
                    .add(cmd("INCR").arg(key("q")))
                    .atomic(),
            )
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::CrossSlot, "{e}");
    });
}

#[test]
fn tasks_share_one_connection_per_node() {
    run(3, 0, |tc| async move {
        let seed = tc.seed().client_name("giong-cluster-share");
        let cluster = Rc::new(Cluster::connect(&[seed]).await.unwrap());
        let prefix = key("share");
        let tasks: Vec<_> = (0..64)
            .map(|t| {
                let cluster = cluster.clone();
                let prefix = prefix.clone();
                giong::spawn(async move {
                    for i in 0..20 {
                        cluster
                            .incr(format!("{prefix}:{}", (t + i) % 16), 1)
                            .await
                            .unwrap();
                    }
                })
            })
            .collect();
        for t in tasks {
            t.await.unwrap();
        }
        let mut total = 0;
        for i in 0..16 {
            total += cluster
                .get::<Option<i64>>(format!("{prefix}:{i}"))
                .await
                .unwrap()
                .unwrap_or(0);
        }
        assert_eq!(total, 64 * 20);
        // One connection to each node, though 64 tasks needed them at once.
        let lists: Vec<String> = cluster.query_all(&cmd("CLIENT").arg("LIST")).await.unwrap();
        for list in lists {
            let ours = list
                .lines()
                .filter(|l| l.contains("name=giong-cluster-share"))
                .count();
            assert_eq!(ours, 1, "{list}");
        }
    });
}

#[test]
fn scripts_loaded_everywhere_and_blocking_commands() {
    run(3, 0, |tc| async move {
        let cluster = Cluster::connect(&[tc.seed()]).await.unwrap();
        let shas: Vec<String> = cluster
            .query_all(&cmd("SCRIPT").arg("LOAD").arg("return KEYS[1]"))
            .await
            .unwrap();
        assert_eq!(shas.len(), 3);
        assert!(shas.windows(2).all(|w| w[0] == w[1]));
        for i in 0..10 {
            let k = format!("{}:{i}", key("sha"));
            let got: String = cluster
                .query(&cmd("EVALSHA").arg(&shas[0]).arg(1).arg(&k))
                .await
                .unwrap();
            assert_eq!(got, k);
        }
        let jobs = key("jobs");
        let mut conn = cluster.client_for(&jobs).await.unwrap();
        let _: i64 = cluster
            .query(&cmd("RPUSH").arg(&jobs).arg("job-1"))
            .await
            .unwrap();
        let job: Option<(String, String)> = conn
            .query_blocking(&cmd("BLPOP").arg(&jobs).arg(5))
            .await
            .unwrap();
        assert_eq!(job, Some((jobs.clone(), "job-1".into())));
    });
}

#[test]
fn follows_a_slot_being_moved() {
    run(3, 0, |tc| async move {
        let cluster = Cluster::connect(&[tc.seed()]).await.unwrap();
        let admin = connect(tc.nodes[0].port).await;
        let old = key("moving");
        cluster.set(&old, "before").await.unwrap();
        let slot = slot_of(&admin, &old).await;
        let src_port = tc.owner(slot).await;
        let dst_port = tc
            .nodes
            .iter()
            .take(tc.primaries)
            .map(|n| n.port)
            .find(|&p| p != src_port)
            .unwrap();
        let (src, dst) = (connect(src_port).await, connect(dst_port).await);
        let (src_id, dst_id) = (&tc.node(src_port).id, &tc.node(dst_port).id);
        let setslot = |what: &str, id: &str| {
            cmd("CLUSTER")
                .arg("SETSLOT")
                .arg(slot)
                .arg(what.to_owned())
                .arg(id.to_owned())
        };
        let _: () = dst.query(&setslot("IMPORTING", src_id)).await.unwrap();
        let _: () = src.query(&setslot("MIGRATING", dst_id)).await.unwrap();
        // A key of the slot that the old node does not have is created on
        // the new one, through ASK and ASKING.
        let new = format!("{{{old}}}:new");
        assert_eq!(slot_of(&admin, &new).await, slot);
        cluster.set(&new, "asked").await.unwrap();
        let count = cmd("CLUSTER").arg("COUNTKEYSINSLOT").arg(slot);
        assert_eq!(dst.query::<i64>(&count).await.unwrap(), 1);
        assert_eq!(src.query::<i64>(&count).await.unwrap(), 1);
        let v: Option<String> = cluster.get(&new).await.unwrap();
        assert_eq!(v.as_deref(), Some("asked"));
        // The old key is still where it was until it is migrated.
        let v: Option<String> = cluster.get(&old).await.unwrap();
        assert_eq!(v.as_deref(), Some("before"));
        let _: Value = src
            .query(
                &cmd("MIGRATE")
                    .arg("127.0.0.1")
                    .arg(dst_port)
                    .arg("")
                    .arg(0)
                    .arg(5000)
                    .arg("KEYS")
                    .arg(&old),
            )
            .await
            .unwrap();
        for n in tc.nodes.iter().take(tc.primaries) {
            let c = connect(n.port).await;
            let _: () = c.query(&setslot("NODE", dst_id)).await.unwrap();
        }
        // The cluster's map still says the old node: MOVED takes the
        // command to the new one.
        let v: Option<String> = cluster.get(&old).await.unwrap();
        assert_eq!(v.as_deref(), Some("before"));
        let v: Option<String> = cluster.get(&new).await.unwrap();
        assert_eq!(v.as_deref(), Some("asked"));
        let direct: Option<String> = dst.get(&old).await.unwrap();
        assert_eq!(direct.as_deref(), Some("before"));
        // A pipeline whose commands are redirected keeps its order.
        let replies: Vec<Option<String>> = cluster
            .pipeline(
                &Pipeline::new()
                    .add(cmd("GET").arg(&old))
                    .add(cmd("GET").arg(&new)),
            )
            .await
            .unwrap();
        assert_eq!(replies, [Some("before".into()), Some("asked".into())]);
    });
}

#[test]
fn follows_a_failover() {
    run(3, 1, |tc| async move {
        let cluster = Cluster::connect(&[tc.seed()]).await.unwrap();
        let admin = connect(tc.nodes[0].port).await;
        let k = key("failover");
        cluster.set(&k, "kept").await.unwrap();
        let old_primary = tc.owner(slot_of(&admin, &k).await).await;
        let index = tc.nodes.iter().position(|n| n.port == old_primary).unwrap();
        let replica = &tc.nodes[tc.primaries + index];
        // Wait for the write to reach the replica.
        let r = connect(replica.port).await;
        wait_until("the replica to have the key", || async {
            let _: () = r.query(&cmd("READONLY")).await.unwrap_or(());
            matches!(r.get::<Option<String>>(&k).await, Ok(Some(_)))
        })
        .await;
        // A manual failover: the replica becomes the primary, and the old
        // primary a replica that answers MOVED.
        let _: () = r.query(&cmd("CLUSTER").arg("FAILOVER")).await.unwrap();
        wait_until("the failover", || async {
            tc.owner(slot_of(&admin, &k).await).await == replica.port
        })
        .await;
        let v: Option<String> = cluster.get(&k).await.unwrap();
        assert_eq!(v.as_deref(), Some("kept"));
        cluster.set(&k, "after").await.unwrap();
        // Then the new primary dies: once its replica (the old primary)
        // takes over, commands work again, and every failure on the way
        // says trying again may work.
        kill(replica.pid);
        let start = Instant::now();
        loop {
            match cluster.get::<Option<String>>(&k).await {
                Ok(v) => {
                    assert_eq!(v.as_deref(), Some("after"));
                    break;
                }
                Err(e) => {
                    assert!(e.is_transient(), "{e}");
                    assert!(start.elapsed() < Duration::from_secs(60), "{e}");
                    giong::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    });
}

#[test]
fn connect_refuses_what_is_not_a_cluster() {
    run(1, 0, |tc| async move {
        let e = Cluster::connect(&[]).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Config);
        let e = Cluster::connect(&[tc.seed().database(1)])
            .await
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Config, "{e}");
        // The first seed refuses connections: the second is used.
        let (_closed, port) = crate::server::closed_port();
        let cluster = Cluster::connect(&[config(port), tc.seed()]).await.unwrap();
        cluster.set(key("seeds"), 1).await.unwrap();
        // A server outside any cluster.
        if let Some(server) = crate::server::server() {
            let e = Cluster::connect(&[server.tcp()]).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Config, "{e}");
            assert!(e.to_string().contains("Client::connect"), "{e}");
        }
    });
}

#[test]
fn cancelled_commands_leave_the_cluster_usable() {
    run(3, 0, |tc| async move {
        let cluster = Rc::new(Cluster::connect(&[tc.seed()]).await.unwrap());
        let prefix = key("cancel");
        // Dropped at once, many while the connections to the other nodes
        // are being opened, and some with a pipeline over every node.
        for round in 0..20u64 {
            let tasks: Vec<_> = (0..16)
                .map(|i| {
                    let cluster = cluster.clone();
                    let k = format!("{prefix}:{i}");
                    giong::spawn(async move {
                        let wait = Duration::from_micros(round * 50);
                        let _ = giong::time::timeout(wait, cluster.incr(&k, 1)).await;
                        let pipe = Pipeline::new()
                            .add(cmd("GET").arg(&k))
                            .add(cmd("GET").arg(format!("{k}:other")));
                        let _ = giong::time::timeout(wait, cluster.pipeline::<Value>(&pipe)).await;
                    })
                })
                .collect();
            for t in tasks {
                t.await.unwrap();
            }
        }
        for i in 0..16 {
            let k = format!("{prefix}:{i}");
            cluster.set(&k, "ok").await.unwrap();
            let v: Option<String> = cluster.get(&k).await.unwrap();
            assert_eq!(v.as_deref(), Some("ok"));
        }
        assert_eq!(cluster.primaries(), 3);
    });
}
