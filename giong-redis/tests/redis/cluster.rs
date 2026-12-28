//! `Cluster` against real Redis Clusters (Linux: the nodes die with the
//! test through `PR_SET_PDEATHSIG`), each test with its own, started
//! from the same `redis-server` as the other tests and killed at its end.

use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{mpsc, Arc};
use std::task::Poll;
use std::time::{Duration, Instant};

use giong::budget::{Budget, Limits};
use giong_redis::{cmd, Client, Cluster, Config, ErrorKind, Pipeline, Value};

use crate::key;
use crate::nodes::{free_port as node_port, kill, spawn, wait_until};

/// One `redis-server` of a test cluster.
struct Node {
    port: u16,
    /// -1 once the test has killed it: a pid is reused once its process
    /// is reaped, so killing it a second time could kill another test's
    /// node (#836).
    pid: Cell<i32>,
    id: String,
}

impl Node {
    /// Kills the node now, and only once.
    fn kill(&self) {
        kill(self.pid.replace(-1));
    }
}

/// A cluster of primaries, each with `replicas` replicas, the slots split
/// evenly between the primaries, then nodes that joined it and serve none.
struct TestCluster {
    nodes: Vec<Node>,
    primaries: usize,
    dir: PathBuf,
}

impl Drop for TestCluster {
    fn drop(&mut self) {
        // Which nodes were still running before the kill, for a failed
        // test's report (#836): the spawning thread reaps a node that died,
        // so a dead one is gone from the process table.
        let running: Vec<(i32, bool)> = self
            .nodes
            .iter()
            .map(|n| {
                let pid = n.pid.get();
                // SAFETY: signal 0 only checks that the process exists.
                (pid, pid > 0 && unsafe { libc::kill(pid, 0) } == 0)
            })
            .collect();
        for n in &self.nodes {
            n.kill();
        }
        // A failed test prints what each node logged: one that crashed, or
        // closed a connection, or met a node of another test, says so there.
        if std::thread::panicking() {
            for (n, (pid, running)) in self.nodes.iter().zip(running) {
                let log = std::fs::read_to_string(self.dir.join(format!("{}.log", n.port)));
                eprintln!(
                    "--- node {} (pid {}, {}) log:\n{}",
                    n.port,
                    pid,
                    match (pid, running) {
                        (-1, _) => "killed by the test",
                        (_, true) => "running",
                        (_, false) => "gone before the kill",
                    },
                    log.unwrap_or_default()
                );
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn launch(bin: &std::path::Path, dir: &std::path::Path, port: u16) -> i32 {
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    for a in ["--port", &port.to_string(), "--bind", "127.0.0.1"] {
        args.push(a.into());
    }
    args.extend(["--cluster-enabled".into(), "yes".into()]);
    args.push("--cluster-config-file".into());
    args.push(dir.join(format!("nodes-{port}.conf")).into());
    for a in [
        "--cluster-node-timeout",
        "2000",
        "--save",
        "",
        "--appendonly",
        "no",
    ] {
        args.push(a.into());
    }
    args.push("--dir".into());
    args.push(dir.into());
    spawn(bin, &dir.join(format!("{port}.log")), &args)
}

/// Waits until every node has finished its handshake with every other
/// one (#969). The first node met the others; they learn of each other
/// from its gossip, and a node learned that way is dropped again when its
/// handshake does not end within the node timeout (2 s here), which a
/// busy machine running several clusters can miss. As redis-cli does when
/// it creates a cluster, a node that still lacks a peer after 2 s meets
/// it itself. A timeout names what each node lacked and its view.
async fn join(clients: &[Client], ports: &[u16]) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut met = Instant::now();
    loop {
        let mut missing = Vec::new();
        let mut views = String::new();
        for (c, &port) in clients.iter().zip(ports) {
            let nodes: String = c.query(&cmd("CLUSTER").arg("NODES")).await.unwrap();
            let known = joined(&nodes);
            missing.extend(
                ports
                    .iter()
                    .filter(|p| !known.contains(p))
                    .map(|&p| (port, p)),
            );
            views.push_str(&format!("--- CLUSTER NODES of {port}:\n{nodes}"));
        }
        if missing.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for every node to know the others; (node, peer it lacks): {missing:?}\n{views}"
        );
        if met.elapsed() >= Duration::from_secs(2) {
            for &(node, peer) in &missing {
                let c = &clients[ports.iter().position(|&p| p == node).unwrap()];
                // A handshake already under way answers OK too.
                if let Err(e) = c
                    .query::<()>(&cmd("CLUSTER").arg("MEET").arg("127.0.0.1").arg(peer))
                    .await
                {
                    eprintln!("node {node} could not meet {peer} again: {e}");
                }
            }
            met = Instant::now();
        }
        giong::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The ports of the nodes a `CLUSTER NODES` answer has joined: itself, and
/// the others with a connected link, out of their handshake.
fn joined(nodes: &str) -> Vec<u16> {
    nodes
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let (addr, flags, link) = (f.get(1)?, f.get(2)?, f.get(7)?);
            let flags: Vec<&str> = flags.split(',').collect();
            let me = flags.contains(&"myself");
            if flags
                .iter()
                .any(|f| matches!(*f, "handshake" | "noaddr" | "fail" | "fail?"))
            {
                return None;
            }
            if !me && *link != "connected" {
                return None;
            }
            addr.split('@').next()?.rsplit(':').next()?.parse().ok()
        })
        .collect()
}

#[test]
fn joined_skips_handshakes_and_links_down() {
    let nodes = "\
59cc634f98debe5d288c5c16930493519bfbde8f :21994@31994 myself,master - 0 0 1 connected 0-5460
8978c6af4684282249285844e7a08c0c66141104 127.0.0.1:21128@31128 master - 0 1765804902948 2 connected 5461-10922
f60f8f2c40841ed62134535953efb342692f60c9 127.0.0.1:15527@25527 handshake - 1765804902948 0 0 disconnected
0a1b2c3d4e5f60718293a4b5c6d7e8f901234567 127.0.0.1:15600@25600 master - 1765804902948 0 0 disconnected
1a1b2c3d4e5f60718293a4b5c6d7e8f901234567 127.0.0.1:15601@25601,host master,fail? - 0 0 0 connected
";
    assert_eq!(joined(nodes), [21994, 21128]);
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

impl TestCluster {
    async fn start(primaries: usize, replicas: usize, spare: usize) -> TestCluster {
        let bin = crate::server::find_bin().expect("redis-server");
        let dir = crate::server::new_dir("giong-rc");
        let total = primaries * (1 + replicas) + spare;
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
                pid: Cell::new(pid),
                id: String::new(),
            });
        }
        let mut clients = Vec::new();
        for n in &mut tc.nodes {
            let c = connect(n.port).await;
            crate::nodes::assert_ours(&c, n.pid.get()).await;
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
        join(&clients, &ports).await;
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
        self.owner_if_any(slot).await.expect("an owner")
    }

    /// The same while a failover goes on, when the slot can be without an
    /// owner for a moment: a node takes the slots from a new primary when it
    /// reads an older message in which that one is still a replica
    /// (`clusterDelNodeSlots`), and gives them back at the next one.
    async fn owner_if_any(&self, slot: u16) -> Option<u16> {
        self.owner_seen_by(self.nodes[0].port, slot).await
    }

    /// The same as the node at `port` sees it.
    async fn owner_seen_by(&self, port: u16, slot: u16) -> Option<u16> {
        let c = connect(port).await;
        let slots: Vec<(i64, i64, u16)> = c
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
                                Value::Array(n) => int(&n[1]) as u16,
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
            .map(|(_, _, port)| port)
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
    run_with_spare(primaries, replicas, 0, f);
}

/// The same with `spare` nodes that serve no slot.
fn run_with_spare<F, Fut>(primaries: usize, replicas: usize, spare: usize, f: F)
where
    F: FnOnce(Rc<TestCluster>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    if !crate::nodes::have_redis() {
        return;
    }
    giong::block_on(async move {
        let tc = Rc::new(TestCluster::start(primaries, replicas, spare).await);
        f(tc).await;
    });
}

/// The ways a cluster can announce its nodes, as `CONFIG SET` settings: by
/// address, by host name, and by the port alone, for a client to use with
/// the host it asked (a cluster behind one address).
const ANNOUNCED: [&str; 3] = ["ip", "hostname", "unknown-endpoint"];

impl TestCluster {
    /// Has every node announce the cluster in one of the ways of
    /// [`ANNOUNCED`]; `false` when this server knows only the first.
    async fn announce(&self, how: &str) -> bool {
        let hostname = if how == "hostname" { "localhost" } else { "" };
        for n in &self.nodes {
            let c = connect(n.port).await;
            for (name, value) in [
                ("cluster-announce-hostname", hostname),
                ("cluster-preferred-endpoint-type", how),
            ] {
                let set = cmd("CONFIG").arg("SET").arg(name).arg(value);
                if c.query::<()>(&set).await.is_err() {
                    return how == "ip";
                }
            }
        }
        // The nodes tell each other their names.
        for n in &self.nodes {
            let c = connect(n.port).await;
            wait_until("every node to know the others' names", || async {
                let nodes: String = c.query(&cmd("CLUSTER").arg("NODES")).await.unwrap();
                let named = |l: &str| l.contains(",localhost") == !hostname.is_empty();
                nodes.lines().all(named)
            })
            .await;
        }
        true
    }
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

/// A node that joined the cluster and serves no slot yet is in no slot map:
/// a slot being moved to it is followed there because the node that
/// redirects lists it, however the cluster names its nodes.
#[test]
fn follows_a_slot_to_a_node_that_had_none() {
    for how in ANNOUNCED {
        run_with_spare(2, 0, 1, |tc| async move {
            if !tc.announce(how).await {
                return;
            }
            // Not by the address the nodes know: where they announce no
            // host, this is the one to go on with.
            let seed = tc.seed().host("localhost");
            let cluster = Cluster::connect(&[seed]).await.unwrap();
            assert_eq!(cluster.primaries(), 2);
            let k = key("first");
            let slot = slot_of(&connect(tc.nodes[0].port).await, &k).await;
            let old = tc.node(tc.owner(slot).await);
            let new = &tc.nodes[2];
            let (src, dst) = (connect(old.port).await, connect(new.port).await);
            let setslot = |what: &str, id: &str| {
                let cmd = cmd("CLUSTER").arg("SETSLOT").arg(slot);
                cmd.arg(what.to_owned()).arg(id.to_owned())
            };
            let _: () = dst.query(&setslot("IMPORTING", &old.id)).await.unwrap();
            let _: () = src.query(&setslot("MIGRATING", &new.id)).await.unwrap();
            // A key the old node does not have: ASK.
            cluster.set(&k, how).await.unwrap();
            let get = Pipeline::new().add(cmd("GET").arg(&k));
            let piped: Vec<String> = cluster.pipeline(&get).await.unwrap();
            assert_eq!(piped, [how]);
            let v: Option<String> = dst.query(&cmd("GET").arg(&k)).await.unwrap_or(None);
            assert_eq!(v, None, "the slot is still the old node's");
            assert_eq!(cluster.primaries(), 2);
            // The new owner is told first, as redis-cli does it.
            for n in tc.nodes.iter().rev() {
                let c = connect(n.port).await;
                let _: () = c.query(&setslot("NODE", &new.id)).await.unwrap();
            }
            // MOVED.
            let v: String = cluster.get(&k).await.unwrap();
            assert_eq!(v, how);
            assert_eq!(cluster.primaries(), 3);
            let v: String = dst.get(&k).await.unwrap();
            assert_eq!(v, how);
        });
    }
}

/// A redirection is a text, which a script can answer with too: one that
/// leads to no node of the cluster is not followed, since the connection
/// would start with the password, but given back as the error it is.
#[test]
fn a_redirection_that_a_script_made_up_leads_nowhere() {
    run(3, 0, |tc| async move {
        let elsewhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        elsewhere.set_nonblocking(true).unwrap();
        let port = elsewhere.local_addr().unwrap().port();
        let untouched = |how: &str, line: &str| {
            let reached = elsewhere.accept().map(|(_, from)| from);
            assert!(reached.is_err(), "{how}: {line} was followed: {reached:?}");
        };
        for how in ANNOUNCED {
            if !tc.announce(how).await {
                continue;
            }
            let seed = tc.seed().user("default").password("of-the-operator");
            let cluster = Cluster::connect(&[seed]).await.unwrap();
            let k = key("script");
            let slot = slot_of(&connect(tc.nodes[0].port).await, &k).await;
            for code in ["MOVED", "ASK"] {
                for host in ["127.0.0.1", "localhost", "", "?"] {
                    // The nodes list what they were told to meet for 2 s, if it
                    // does not answer on the bus port given last here.
                    for n in &tc.nodes {
                        let c = connect(n.port).await;
                        wait_until("the address to be listed", || async {
                            let meet = cmd("CLUSTER").arg("MEET").arg("127.0.0.1");
                            c.query::<()>(&meet.arg(port).arg(1)).await.unwrap();
                            let list = cmd("CLUSTER").arg("NODES");
                            let nodes: String = c.query(&list).await.unwrap();
                            nodes.contains(&format!(":{port}@1 handshake"))
                        })
                        .await;
                    }
                    let line = format!("{code} {slot} {host}:{port}");
                    let script = format!("return redis.error_reply('{line}')");
                    let eval = cmd("EVAL").arg(script).arg(1).arg(&k);
                    let e = cluster.query::<Value>(&eval).await.unwrap_err();
                    untouched(how, &line);
                    assert_eq!(e.kind(), ErrorKind::Server, "{how} {line}: {e}");
                    assert_eq!(e.server_code(), Some(code), "{how} {line}: {e}");
                    let pipe = Pipeline::new()
                        .add(cmd("SET").arg(&k).arg(&line))
                        .add(eval)
                        .add(cmd("GET").arg(&k));
                    let replies: Vec<Value> = cluster.pipeline(&pipe).await.unwrap();
                    assert!(matches!(&replies[1], Value::Error(e) if e.code() == code));
                    untouched(how, &line);
                    assert_eq!(replies[2], Value::Bulk(line.into_bytes()));
                }
            }
            // The slot is still where it was, for everybody.
            assert!(!format!("{cluster:?}").contains(&port.to_string()));
            cluster.set(&k, "kept").await.unwrap();
            assert_eq!(cluster.primaries(), 3);
        }
    });
}

/// The words of the next command that a made-up node reads, `None` at the end.
fn command(from: &mut impl BufRead) -> Option<Vec<String>> {
    /// A line such as `*2` or `$5`, without its mark.
    fn number(from: &mut impl BufRead, mark: char) -> Option<usize> {
        let mut line = String::new();
        from.read_line(&mut line).ok()?;
        line.strip_prefix(mark)?.trim_end().parse().ok()
    }
    let mut words = Vec::new();
    for _ in 0..number(from, '*')? {
        let len = number(from, '$')?;
        let mut word = vec![0; len + 2];
        from.read_exact(&mut word).ok()?;
        word.truncate(len);
        words.push(String::from_utf8(word).ok()?);
    }
    Some(words)
}

/// A `MOVED` to a node the client does not know, from a node that is gone
/// before it can say whether it lists it: the command did not run there, so
/// it goes where the map read next says. Both nodes are made up here, since a
/// real one does not go away between its two answers when asked to.
#[test]
fn a_node_that_goes_away_after_it_redirected_costs_one_more_look_at_the_map() {
    let listeners = [(); 2].map(|()| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
    let ports = [0, 1].map(|i| listeners[i].local_addr().unwrap().port());
    // How often the first node redirected, and was asked for the map after.
    let redirected = Arc::new(AtomicUsize::new(0));
    let asked = Arc::new(AtomicUsize::new(0));
    for (i, listener) in listeners.into_iter().enumerate() {
        let (redirected, asked) = (redirected.clone(), asked.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let (redirected, asked) = (redirected.clone(), asked.clone());
                std::thread::spawn(move || {
                    let mut from = BufReader::new(stream.try_clone().unwrap());
                    while let Some(words) = command(&mut from) {
                        let words: Vec<&str> = words.iter().map(String::as_str).collect();
                        let answer = match (&words[..], i) {
                            (["HELLO", ..], _) => {
                                "%1\r\n$7\r\nversion\r\n$5\r\n8.0.0\r\n".to_owned()
                            }
                            (["CLUSTER", "SLOTS"], _) => {
                                let mut serving = ports[0];
                                if redirected.load(SeqCst) > 0 {
                                    if asked.fetch_add(1, SeqCst) == 0 {
                                        return; // Gone, with the connection.
                                    }
                                    serving = ports[1];
                                }
                                format!(
                                    "*1\r\n*3\r\n:0\r\n:16383\r\n\
                                     *2\r\n$9\r\n127.0.0.1\r\n:{serving}\r\n"
                                )
                            }
                            (["GET", _], 0) => {
                                redirected.fetch_add(1, SeqCst);
                                format!("-MOVED 7 127.0.0.1:{}\r\n", ports[1])
                            }
                            (["GET", _], _) => "+moved\r\n".to_owned(),
                            _ => "-ERR not known here\r\n".to_owned(),
                        };
                        if stream.write_all(answer.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
    }
    giong::block_on(async move {
        let cluster = Cluster::connect(&[config(ports[0])]).await.unwrap();
        let got: String = cluster.get("k").await.unwrap();
        assert_eq!(got, "moved");
        assert_eq!(redirected.load(SeqCst), 1);
        assert!(asked.load(SeqCst) >= 2);
        // From here on it goes there directly.
        let got: String = cluster.get("k").await.unwrap();
        assert_eq!((got.as_str(), redirected.load(SeqCst)), ("moved", 1));
    });
}

/// The first connection and the slot map are every task's: neither the reader
/// of the one nor reading the other again takes a place in the budget of the
/// tenant that connected and was redirected. Its next task need not wait for
/// the answer, and what it is up to holds up nobody else's commands.
#[test]
fn what_every_task_uses_is_outside_the_budget_of_the_one_that_needs_it_first() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // Asked for the map after it redirected, the node says so and answers
    // once it may.
    let (asks, asked) = mpsc::channel::<()>();
    let (may, answer) = mpsc::channel::<()>();
    let answer = Arc::new(std::sync::Mutex::new(answer));
    let redirected = Arc::new(AtomicUsize::new(0));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (asks, answer) = (asks.clone(), answer.clone());
            let redirected = redirected.clone();
            std::thread::spawn(move || {
                let mut from = BufReader::new(stream.try_clone().unwrap());
                while let Some(words) = command(&mut from) {
                    let words: Vec<&str> = words.iter().map(String::as_str).collect();
                    let answer = match &words[..] {
                        ["HELLO", ..] => "%1\r\n$7\r\nversion\r\n$5\r\n8.0.0\r\n".to_owned(),
                        ["CLUSTER", "SLOTS"] => {
                            if redirected.load(SeqCst) > 0 {
                                let _ = asks.send(());
                                let _ = answer.lock().unwrap().recv();
                            }
                            format!(
                                "*1\r\n*3\r\n:0\r\n:16383\r\n\
                                 *2\r\n$9\r\n127.0.0.1\r\n:{port}\r\n"
                            )
                        }
                        // To the node itself, which the client knows: the
                        // command goes there at once, and the map is read in
                        // the background.
                        ["GET", _] if redirected.fetch_add(1, SeqCst) == 0 => {
                            format!("-MOVED 7 127.0.0.1:{port}\r\n")
                        }
                        ["GET", _] => "+moved\r\n".to_owned(),
                        _ => "-ERR not known here\r\n".to_owned(),
                    };
                    if stream.write_all(answer.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    giong::block_on(async move {
        let tenant = Budget::new("tenant", Limits::new().tasks(1));
        let connect = tenant.spawn(async move { Cluster::connect(&[config(port)]).await });
        let cluster = Rc::new(connect.await.await.unwrap().unwrap());
        // The map read by `connect` is not one that was read a moment ago.
        giong::time::sleep(Duration::from_millis(200)).await;
        let stats = tenant.stats();
        assert_eq!((stats.tasks.used, stats.io.used), (0, 0), "{stats:?}");
        let same = cluster.clone();
        let got = tenant.spawn(async move { same.get::<String>("k").await });
        let limit = Duration::from_secs(20);
        // Sent again to the node before the map is asked for, so that it is
        // answered although the map is not.
        let got = giong::time::timeout(limit, got.await).await;
        assert_eq!(got.expect("no answer").unwrap().unwrap(), "moved");
        let asked = giong::spawn_blocking(move || asked.recv_timeout(limit)).await;
        asked.unwrap().expect("the map was not read again");
        assert_eq!(tenant.stats().tasks.used, 0, "{:?}", tenant.stats());
        may.send(()).unwrap();
    });
}

/// Serves `listener` as a made-up node: `answer` has the reply to each
/// command but `HELLO`, or none for one it does not know. Returns how many
/// connections it took.
fn made_up_node(
    listener: std::net::TcpListener,
    answer: impl Fn(&[&str]) -> Option<String> + Send + Sync + 'static,
) -> Arc<AtomicUsize> {
    let answer = Arc::new(answer);
    let connections = Arc::new(AtomicUsize::new(0));
    let taken = connections.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            taken.fetch_add(1, SeqCst);
            let answer = answer.clone();
            std::thread::spawn(move || {
                let mut from = BufReader::new(stream.try_clone().unwrap());
                while let Some(words) = command(&mut from) {
                    let words: Vec<&str> = words.iter().map(String::as_str).collect();
                    let reply = match words[0] {
                        "HELLO" => "%1\r\n$7\r\nversion\r\n$5\r\n8.0.0\r\n".to_owned(),
                        _ => answer(&words).unwrap_or("-ERR not known here\r\n".to_owned()),
                    };
                    if stream.write_all(reply.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    connections
}

/// `CLUSTER SLOTS` of a cluster in which one node serves every slot.
fn served_by(port: u16) -> String {
    format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{port}\r\n")
}

/// Polls `fut` once, and expects it to wait for something.
async fn begin<F: Future>(fut: Pin<&mut F>) {
    let mut fut = Some(fut);
    let waits = poll_fn(|cx| Poll::Ready(fut.take().unwrap().poll(cx).is_pending())).await;
    assert!(waits, "it ended at once");
}

/// The first command that needs a node's connection opens it for all. When its
/// future was not polled again (one arm of a loop over several, say), the
/// connection was not opened, and the commands of every other task waited for
/// it past every timeout.
#[test]
fn a_command_that_is_no_longer_polled_holds_up_no_other_ones_connection() {
    let listeners = [(); 2].map(|()| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
    let ports = [0, 1].map(|i| listeners[i].local_addr().unwrap().port());
    let [seed, serving] = listeners;
    made_up_node(seed, move |words| match words {
        ["CLUSTER", "SLOTS"] => Some(served_by(ports[1])),
        _ => None,
    });
    let connections = made_up_node(serving, |words| match words {
        ["GET", _] => Some("+here\r\n".to_owned()),
        _ => None,
    });
    giong::block_on(async move {
        for (i, dropped) in [false, true].into_iter().enumerate() {
            let cluster = Cluster::connect(&[config(ports[0])]).await.unwrap();
            let mut first = Some(Box::pin(cluster.get::<String>("k")));
            begin(first.as_mut().unwrap().as_mut()).await;
            if dropped {
                first = None;
            }
            let others = cluster.get::<String>("k");
            let got = giong::time::timeout(Duration::from_secs(30), others).await;
            let got = got.expect("held up by a command that is not polled");
            assert_eq!(got.unwrap(), "here", "dropped: {dropped}");
            // Polled again, it goes on, on the same connection.
            if let Some(first) = first {
                assert_eq!(first.await.unwrap(), "here");
            }
            assert_eq!(connections.load(SeqCst), i + 1, "dropped: {dropped}");
        }
        // Nor does the connection count in the budget of the first one.
        let tenant = Budget::new("tenant", Limits::new());
        let cluster = Cluster::connect(&[config(ports[0])]).await.unwrap();
        let first = tenant.spawn(async move {
            let got = cluster.get::<String>("k").await;
            (cluster, got)
        });
        let (_cluster, got) = first.await.await.unwrap();
        assert_eq!(got.unwrap(), "here");
        let stats = tenant.stats();
        assert_eq!((stats.tasks.used, stats.io.used), (0, 0), "{stats:?}");
    });
}

/// So is the slot map read for all by the first command that needs it anew.
#[test]
fn a_command_that_is_no_longer_polled_holds_up_no_other_ones_slot_map() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let gets = AtomicUsize::new(0);
    let maps = Arc::new(AtomicUsize::new(0));
    // The second read of the map waits until it may be answered.
    let (may, answer) = mpsc::channel::<()>();
    let answer = std::sync::Mutex::new(answer);
    made_up_node(listener, {
        let maps = maps.clone();
        move |words| match words {
            ["CLUSTER", "SLOTS"] => {
                if maps.fetch_add(1, SeqCst) == 1 {
                    let _ = answer.lock().unwrap().recv();
                }
                Some(served_by(port))
            }
            // The first command, and the second once.
            ["GET", _] if gets.fetch_add(1, SeqCst) < 2 => {
                Some("-CLUSTERDOWN The cluster is down\r\n".to_owned())
            }
            ["GET", _] => Some("+here\r\n".to_owned()),
            _ => None,
        }
    });
    giong::block_on(async move {
        let cluster = Cluster::connect(&[config(port)]).await.unwrap();
        let mut first = Box::pin(cluster.get::<String>("k"));
        // Until it has asked for the map.
        let asked = Instant::now();
        while maps.load(SeqCst) < 2 {
            assert!(asked.elapsed() < Duration::from_secs(30), "never asked");
            begin(first.as_mut()).await;
            giong::time::sleep(Duration::from_millis(1)).await;
        }
        may.send(()).unwrap();
        let others = cluster.get::<String>("k");
        let got = giong::time::timeout(Duration::from_secs(30), others).await;
        let got = got.expect("held up by a command that is not polled");
        assert_eq!(got.unwrap(), "here");
        assert_eq!(first.await.unwrap(), "here");
    });
}

/// A task that waited for a read of the slot map gets the result of that read,
/// also when it looks only once the next one has begun.
#[test]
fn whoever_waits_for_the_slot_map_gets_the_result_of_that_read() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let gets = AtomicUsize::new(0);
    let maps = Arc::new(AtomicUsize::new(0));
    // The fourth read of the map waits until it may be answered.
    let (may, answer) = mpsc::channel::<()>();
    let answer = std::sync::Mutex::new(answer);
    made_up_node(listener, {
        let maps = maps.clone();
        move |words| match words {
            ["CLUSTER", "SLOTS"] => match maps.fetch_add(1, SeqCst) {
                // No node has been given slots yet.
                0 | 1 => Some("*0\r\n".to_owned()),
                n => {
                    if n == 3 {
                        let _ = answer.lock().unwrap().recv();
                    }
                    Some(served_by(port))
                }
            },
            ["GET", _] if gets.fetch_add(1, SeqCst) == 0 => {
                Some("-CLUSTERDOWN The cluster is down\r\n".to_owned())
            }
            ["GET", _] => Some("+here\r\n".to_owned()),
            ["PING"] => Some("+PONG\r\n".to_owned()),
            _ => None,
        }
    });
    giong::block_on(async move {
        let cluster = Cluster::connect(&[config(port)]).await.unwrap();
        let ping = cmd("PING");
        let e = cluster.query_all::<String>(&ping).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Cluster, "{e}");
        assert!(e.to_string().contains("no slots"), "{e}");
        let mut waited = Box::pin(cluster.query_all::<String>(&ping));
        begin(waited.as_mut()).await;
        // The same read of the map gives this one its answer.
        let other = cluster.query_all::<String>(&ping);
        let other = giong::time::timeout(Duration::from_secs(30), other).await;
        assert_eq!(other.expect("no slot map").unwrap(), ["PONG"]);
        assert_eq!(maps.load(SeqCst), 3);
        let mut next = Box::pin(cluster.get::<String>("k"));
        let asked = Instant::now();
        while maps.load(SeqCst) < 4 {
            assert!(asked.elapsed() < Duration::from_secs(30), "never asked");
            begin(next.as_mut()).await;
            giong::time::sleep(Duration::from_millis(1)).await;
        }
        // It has its map, and sends its command (behind that read).
        begin(waited.as_mut()).await;
        may.send(()).unwrap();
        assert_eq!(waited.await.unwrap(), ["PONG"]);
        assert_eq!(next.await.unwrap(), "here");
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
            tc.owner_if_any(slot_of(&admin, &k).await).await == Some(replica.port)
        })
        .await;
        let v: Option<String> = cluster.get(&k).await.unwrap();
        assert_eq!(v.as_deref(), Some("kept"));
        cluster.set(&k, "after").await.unwrap();
        // The old primary must follow the new one before that one dies. It
        // turns into a replica only when it hears of the new epoch, which a
        // busy machine can put seconds after the slot has moved, and a
        // replica that never had a link to its primary does not stand for
        // election (`cluster-replica-validity-factor`): the cluster would
        // stay down for good. Nor does one that has just taken the slots
        // from its primary (see `owner_if_any`) and never hears of them
        // again (#1314).
        let old = connect(old_primary).await;
        let slot = slot_of(&admin, &k).await;
        wait_until("the old primary to follow the new one", || async {
            let info: Result<String, _> = old.query(&cmd("INFO").arg("replication")).await;
            info.is_ok_and(|i| i.contains("role:slave") && i.contains("master_link_status:up"))
                && tc.owner_seen_by(old_primary, slot).await == Some(replica.port)
        })
        .await;
        drop(old);
        // Then the new primary dies: once its replica (the old primary)
        // takes over, commands work again, and every failure on the way
        // says trying again may work.
        replica.kill();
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

/// Like a pool, a cluster stands for the grants of the code that connected
/// to it: the connections to its other nodes are opened under those, for a
/// task under a grant that allows nothing too, and not told apart by who
/// needed one first.
#[cfg(feature = "unstable-grants")]
#[test]
fn nodes_are_reached_under_the_grants_of_the_cluster() {
    use giong::grant::Grant;

    run(3, 0, |tc| async move {
        let cluster = Cluster::connect(&[tc.seed()]).await.unwrap();
        let nothing = Grant::builder("nothing").build().unwrap();
        let inside = nothing.scope(|| async {
            for i in 0..16 {
                cluster.set(&format!("{}:{i}", key("grant")), "ok").await?;
            }
            let own = cluster.client_for(&key("grant")).await?;
            own.query::<String>(&cmd("PING")).await?;
            Ok::<_, std::io::Error>(())
        });
        inside.await.unwrap();
    });
}

/// What a grant refuses is not asked again and again: the error comes at
/// once, and the journal keeps room for others. A command without a key goes
/// to a node that the grant allows.
#[cfg(feature = "unstable-grants")]
#[test]
fn a_node_that_the_grant_refuses_is_tried_once() {
    use giong::grant::{recent_decisions, Grant, Verdict};

    run(3, 0, |tc| async move {
        let port = tc.nodes[0].port;
        let any = connect(port).await;
        let mut theirs = key("theirs");
        while tc.owner(slot_of(&any, &theirs).await).await == port {
            theirs = key("theirs");
        }
        let grant = Grant::builder("one node").connect(&format!("127.0.0.1:{port}"));
        let grant = grant.build().unwrap();
        let inside = grant.scope(|| async {
            let cluster = Cluster::connect(&[tc.seed()]).await?;
            let refusals = || {
                let mut all = recent_decisions();
                all.retain(|d| d.grant == "one node" && d.verdict == Verdict::Refused);
                all.len()
            };
            let get = Pipeline::new()
                .add(cmd("GET").arg(&theirs))
                .add(cmd("GET").arg(&theirs));
            for way in 0..3 {
                let before = refusals();
                let e = match way {
                    0 => cluster.set(&theirs, 1).await.unwrap_err(),
                    1 => cluster.pipeline::<Value>(&get).await.unwrap_err(),
                    _ => cluster.client_for(&theirs).await.unwrap_err(),
                };
                assert!(giong::grant::is_refusal(&e), "{e}");
                // The map may be read again too, from up to two others.
                assert!(refusals() - before <= 3, "way {way}");
            }
            for _ in 0..6 {
                cluster.query::<String>(&cmd("PING")).await?;
                let pings = Pipeline::new().add(cmd("PING")).add(cmd("PING"));
                cluster.pipeline::<Value>(&pings).await?;
            }
            Ok::<_, std::io::Error>(())
        });
        inside.await.unwrap();
    });
}
