//! Redis Cluster: commands sent to the node that serves their keys.

mod keys;
pub(crate) mod slot;
mod topology;

use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use giong::companion::MadeUnder;
use giong::time::Instant;

use crate::client::Client;
use crate::cmd::{cmd, Cmd, Pipeline};
use crate::commands::commands;
use crate::config::{Config, Host};
use crate::error::{Error, ErrorKind};
use crate::value::{FromValue, ToArg, Value};

use keys::{KeyInfo, KeyTable};
use slot::SLOTS;
use topology::Addr;

/// How many times a command is redirected (`MOVED`, `ASK`) or tried again
/// (`TRYAGAIN`, `CLUSTERDOWN`, a node that cannot be reached) before it
/// fails with [`ErrorKind::Cluster`].
const MAX_REDIRECTS: u32 = 5;

/// A slot no node serves.
const UNSERVED: u16 = u16::MAX;

/// The shortest time between two reads of the slot map that a redirection
/// asks for: a resharding moves many slots, and the first read has them
/// all.
const REFRESH_SPACING: Duration = Duration::from_millis(100);

/// A connection to a Redis Cluster: each command goes to the primary that
/// serves its keys.
///
/// ```no_run
/// use giong_redis::{cmd, Cluster, Config, Pipeline};
///
/// fn main() -> Result<(), giong_redis::Error> {
///     let seed = Config::from_url("redis://10.0.0.1:6379")?;
///     giong::block_on(async {
///         let cluster = Cluster::connect(&[seed]).await?;
///         cluster.set("user:{42}:name", "Ann").await?;
///         let name: Option<String> = cluster.get("user:{42}:name").await?;
///         // A pipeline may span nodes: each part goes to its node, all at
///         // once, and the replies come back in order.
///         let (a, b): (Option<String>, Option<String>) = cluster
///             .pipeline(&Pipeline::new().add(cmd("GET").arg("a")).add(cmd("GET").arg("b")))
///             .await?;
///         println!("{name:?} {a:?} {b:?}");
///         Ok(())
///     })
/// }
/// ```
///
/// **One connection per primary, shared.** Like a [`Client`], its methods
/// take `&self` and every task of a worker can share it (behind an `Rc`):
/// the commands of all tasks for one node are written together on that
/// node's connection. It lives on the worker thread that opened it; open
/// one per worker.
///
/// **Routing.** The key of each command is found from the server's own
/// `COMMAND` table, read once when connecting, so module commands and
/// scripts (`EVAL script 1 key`) are routed too. A command without keys
/// (`PING`, `INFO`) goes to any primary; [`query_all`](Self::query_all)
/// sends one to every primary. The keys of one command, or of an
/// [atomic](Pipeline::atomic) pipeline, must be in one hash slot: keys
/// that share a hash tag (`{user:42}:cart`, `{user:42}:orders`) do;
/// otherwise the command fails with [`ErrorKind::CrossSlot`] and nothing
/// is sent.
///
/// **Changes in the cluster** are followed by themselves: a command sent
/// to a node that no longer serves its slot is redirected (`MOVED`,
/// `ASK`) to the one that does, and the slot map is read again (`CLUSTER
/// SLOTS`) after a redirection, a failover or a node that cannot be
/// reached; `TRYAGAIN` and `CLUSTERDOWN` are tried again after a short
/// wait. After five redirections or tries, the command fails with
/// [`ErrorKind::Cluster`]. A command in flight when its node's connection
/// breaks fails with [`ErrorKind::Closed`], as on a [`Client`], since it
/// may have run; the next command connects again.
///
/// A redirection is followed only to a node that the cluster itself lists
/// (`CLUSTER SLOTS`, `CLUSTER NODES`): a script can answer with a text that
/// looks like one, and each connection starts with the password. Any other
/// comes back as the server's error ([`ErrorKind::Server`]). What the nodes
/// list is up to their administrators: a user that may run `CONFIG SET
/// cluster-announce-ip` or `CLUSTER MEET` can send every client of the
/// cluster elsewhere, so code that is not trusted needs a cluster logged in
/// as a user without them (`-@admin` in its ACL).
///
/// It reads from and writes to primaries only. Blocking commands and
/// `WATCH` need a connection of their own: [`client_for`](Self::client_for).
pub struct Cluster {
    inner: Rc<Inner>,
}

struct Inner {
    /// The settings of every node: the first seed's, with the node's host
    /// and port.
    template: Config,
    seeds: Vec<Config>,
    keys: KeyTable,
    map: RefCell<Map>,
    refresh: RefCell<Refresh>,
    /// Where the next command without keys goes.
    next_any: Cell<usize>,
    /// Those of the code that connected to the cluster: every connection to
    /// it is opened under them, whichever task's command needs one.
    grants: MadeUnder,
}

/// Which primary serves each slot.
struct Map {
    /// For each slot, its primary's index in `primaries`, or [`UNSERVED`].
    slots: Box<[u16]>,
    primaries: Vec<Rc<Node>>,
    /// Nodes met in an `ASK` that serve no slot yet, but are listed.
    others: Vec<Rc<Node>>,
}

#[derive(Default)]
struct Refresh {
    running: bool,
    /// Counts the reads of the slot map that ended.
    done: u64,
    /// Why the last one failed.
    error: Option<Error>,
    last: Option<Instant>,
    waiters: Vec<Waker>,
}

/// A node of the cluster and its shared connection.
struct Node {
    addr: Addr,
    config: Config,
    conn: RefCell<NodeConn>,
    /// The cluster's.
    grants: MadeUnder,
}

#[derive(Default)]
struct NodeConn {
    client: Option<Rc<Client>>,
    /// The connection is being opened; the tasks that need it wait.
    opening: bool,
    /// Counts the attempts to open it that ended.
    attempts: u64,
    /// Why the last attempt failed.
    error: Option<Error>,
    waiters: Vec<Waker>,
}

impl Node {
    fn new(addr: Addr, template: &Config, grants: &MadeUnder) -> Rc<Node> {
        Rc::new(Node {
            config: template.for_node(&addr.host, addr.port),
            addr,
            conn: RefCell::default(),
            grants: grants.clone(),
        })
    }

    /// The node's connection, opened if it is not open: once for all the
    /// tasks that wait for it.
    async fn client(self: &Rc<Self>) -> Result<Rc<Client>, Error> {
        loop {
            let (attempt, open) = {
                let mut c = self.conn.borrow_mut();
                if let Some(client) = &c.client {
                    if !client.is_closed() && !client.is_stale() {
                        return Ok(client.clone());
                    }
                    c.client = None;
                }
                let open = !c.opening;
                if open {
                    c.opening = true;
                    c.error = None;
                }
                (c.attempts, open)
            };
            if open {
                // Every task of the worker shares the connection. So it is
                // opened in a task of its own, not in the one that needs it
                // first, whose future may not be polled again, and neither
                // in the budget nor under the grants of that one.
                let opening = Opening { node: self.clone() };
                let open = || giong::budget::outside(|| giong::spawn(opening.run()));
                drop(self.grants.call(open));
            }
            // No longer than the connect timeout, which ends the attempt.
            poll_fn(|cx| {
                let mut c = self.conn.borrow_mut();
                if c.attempts != attempt {
                    return Poll::Ready(());
                }
                c.waiters.push(giong::companion::kept_waker(cx.waker()));
                Poll::Pending
            })
            .await;
            let c = self.conn.borrow();
            match (&c.client, &c.error) {
                (Some(client), _) => return Ok(client.clone()),
                (None, Some(e)) => return Err(e.clone()),
                // It closed or failed, and is being opened again since.
                (None, None) => {}
            }
        }
    }

    /// Sets a connection that is already open, when nothing better is.
    fn adopt(&self, client: Rc<Client>) {
        let mut c = self.conn.borrow_mut();
        if c.client.is_none() && !c.opening {
            c.client = Some(client);
        }
    }
}

/// A connection being opened. However that ends, the tasks waiting for it go
/// on.
struct Opening {
    node: Rc<Node>,
}

impl Opening {
    async fn run(self) {
        let result = Client::connect(&self.node.config).await;
        let mut c = self.node.conn.borrow_mut();
        match result {
            Ok(client) => c.client = Some(Rc::new(client)),
            Err(e) => c.error = Some(e),
        }
    }
}

impl Drop for Opening {
    /// Ends the attempt: the waiting tasks take its connection or its error.
    fn drop(&mut self) {
        let mut c = self.node.conn.borrow_mut();
        if c.client.is_none() && c.error.is_none() {
            // Its task panicked, or went with the runtime.
            c.error = Some(Error::new(
                ErrorKind::Connect,
                format!("opening a connection to {} was cut off", self.node.addr),
            ));
        }
        c.opening = false;
        c.attempts += 1;
        for w in c.waiters.drain(..) {
            crate::wake(w);
        }
    }
}

/// What a command was sent as.
enum Request<'a> {
    Cmd(&'a Cmd),
    Raw(&'static str, &'a [&'a dyn ToArg]),
    Pipeline(&'a Pipeline),
}

impl Request<'_> {
    async fn send(&self, client: &Client, asking: bool) -> Result<Value, Error> {
        match self {
            Request::Cmd(c) => client.query_routed(c, asking).await,
            Request::Raw(name, args) => client.query_raw_routed(name, args, asking).await,
            Request::Pipeline(p) => client.pipeline_routed(p, asking).await,
        }
    }
}

/// Where a command is sent.
enum Target {
    /// The primary that serves the slot.
    Slot(u16),
    /// Any primary: the command has no key.
    Any,
    /// A node that imports the slot, after `ASKING`.
    Ask(Rc<Node>),
}

impl Cluster {
    /// Connects to a Redis Cluster through one of `seeds`, tried in turn,
    /// and reads which primary serves which slot. The other nodes are
    /// connected to as commands need them.
    ///
    /// Every node is reached with the first seed's settings (user,
    /// password, TLS, timeouts, limits), with the node's host and port as
    /// the cluster announces them; TLS checks the certificate against that
    /// host. One seed is enough, and a managed cluster's configuration
    /// endpoint is one; more help when a node is down at start.
    ///
    /// ```no_run
    /// use giong_redis::{Cluster, Config};
    /// # async fn f() -> Result<(), giong_redis::Error> {
    /// let cluster = Cluster::connect(&[
    ///     Config::from_url("rediss://app:secret@cache-0.internal:6379")?,
    ///     Config::from_url("rediss://app:secret@cache-1.internal:6379")?,
    /// ])
    /// .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// Fails with [`ErrorKind::Config`] when `seeds` is empty, a seed is a
    /// Unix socket, or asks for a database other than 0 (a cluster has one
    /// database), with the error of the last seed when none can be
    /// reached; and with [`ErrorKind::Config`] too when a seed is not part
    /// of a cluster (use [`Client`] for it).
    ///
    /// # Panics
    ///
    /// Panics when called outside of a giong runtime.
    ///
    /// Cancel safe: if the future is dropped, the connections being opened
    /// are closed.
    pub async fn connect(seeds: &[Config]) -> Result<Cluster, Error> {
        let Some(template) = seeds.first() else {
            return Err(Error::config(
                "Cluster::connect needs at least one seed: the Config of one node of the cluster",
            ));
        };
        for seed in seeds {
            #[cfg(feature = "sentinel")]
            if seed.sentinel.is_some() {
                return Err(Error::config(format!(
                    "a Redis Cluster fails over by itself, without sentinels, but the seed {} \
                     names sentinels; give the host and port of one of its nodes instead",
                    seed.target()
                )));
            }
            if matches!(seed.host, Host::Unix(_)) {
                return Err(Error::config(format!(
                    "a Redis Cluster is reached over TCP, but the seed {} is a Unix socket; give \
                     the host and port of one of its nodes",
                    seed.target()
                )));
            }
            if seed.database != 0 {
                return Err(Error::config(format!(
                    "a Redis Cluster has only database 0, but the seed {} asks for database {}; \
                     drop /{} from the URL (Config::database)",
                    seed.target(),
                    seed.database,
                    seed.database
                )));
            }
        }
        let mut last = None;
        for seed in seeds {
            // Outside the budget of the task that connects: the connection
            // serves its node for every task that uses the cluster.
            match giong::budget::run_outside(first_contact(seed)).await {
                Ok((client, ranges, keys)) => {
                    let inner = Rc::new(Inner {
                        template: template.clone(),
                        seeds: seeds.to_vec(),
                        keys,
                        map: RefCell::new(Map {
                            slots: vec![UNSERVED; SLOTS].into_boxed_slice(),
                            primaries: Vec::new(),
                            others: Vec::new(),
                        }),
                        refresh: RefCell::default(),
                        next_any: Cell::new(0),
                        grants: MadeUnder::new(),
                    });
                    inner.install(ranges);
                    // The seed's connection serves its node, when it is a
                    // primary.
                    if let Host::Tcp(host) = &seed.host {
                        let addr = Addr {
                            host: host.clone(),
                            port: seed.port,
                        };
                        if let Some(node) = inner.known(&addr) {
                            node.adopt(Rc::new(client));
                        }
                    }
                    return Ok(Cluster { inner });
                }
                // A seed outside any cluster: the configuration is wrong.
                Err(e) if e.kind() == ErrorKind::Config => return Err(e),
                Err(e) => last = Some(e),
            }
        }
        Err(last.expect("at least one seed"))
    }

    /// Sends a command to the primary that serves its keys and converts the
    /// reply to `T`; see [`Client::query`].
    ///
    /// Fails with [`ErrorKind::CrossSlot`] when its keys are in different
    /// hash slots, and with [`ErrorKind::Cluster`] when no node can serve
    /// it.
    ///
    /// Not cancel safe: if the future is dropped, the command may still run
    /// on the server.
    pub async fn query<T: FromValue>(&self, cmd: &Cmd) -> Result<T, Error> {
        check(cmd)?;
        let slot = self.inner.slot_of(cmd).await?;
        let value = self.inner.run(slot, &Request::Cmd(cmd)).await?;
        T::from_value(value)
    }

    /// A command the crate builds itself (the command methods): its key,
    /// if it has one, is its first argument.
    pub(crate) async fn query_raw<T: FromValue>(
        &self,
        name: &'static str,
        args: &[&dyn ToArg],
    ) -> Result<T, Error> {
        let slot = match (name, args.first()) {
            ("PING" | "PUBLISH", _) | (_, None) => None,
            (_, Some(key)) => {
                let mut buf = Vec::new();
                crate::value::write_bulk(&mut buf, key);
                Some(slot::slot(bulk_body(&buf)))
            }
        };
        let value = self.inner.run(slot, &Request::Raw(name, args)).await?;
        T::from_value(value)
    }

    /// Sends the commands of a pipeline and returns their replies in
    /// order; see [`Client::pipeline`].
    ///
    /// A pipeline that is not atomic may span slots and nodes: the
    /// commands for each node are sent together, to all nodes at once, and
    /// a command redirected elsewhere is sent there after. An
    /// [atomic](Pipeline::atomic) one runs on one node, so its keys must be
    /// in one slot ([`ErrorKind::CrossSlot`] otherwise).
    ///
    /// Not cancel safe, like [`query`](Self::query).
    pub async fn pipeline<T: FromValue>(&self, pipe: &Pipeline) -> Result<T, Error> {
        let atomic = pipe.is_atomic();
        pipe.check(atomic)?;
        for c in pipe.commands() {
            check(c)?;
        }
        if pipe.is_empty() {
            return T::from_value(Value::Array(Vec::new()));
        }
        let mut slots = Vec::with_capacity(pipe.len());
        for c in pipe.commands() {
            slots.push(self.inner.slot_of(c).await?);
        }
        if atomic {
            let slot = one_slot(pipe, &slots)?;
            let value = self.inner.run(slot, &Request::Pipeline(pipe)).await?;
            if matches!(value, Value::Nil) {
                return Err(Error::new(
                    ErrorKind::Server,
                    "the transaction did not run: EXEC answered nil, as it does when a key \
                     WATCHed on this connection changed; use Cluster::client_for and \
                     Client::watch for optimistic transactions",
                ));
            }
            return T::from_value(value);
        }
        let replies = self.inner.spread(pipe, &slots).await?;
        T::from_value(Value::Array(replies))
    }

    /// Sends a command to every primary, all at once, and returns their
    /// replies, in no particular order: for commands that act on one node,
    /// such as `SCRIPT LOAD`, `FUNCTION LOAD`, `FLUSHALL`, `DBSIZE` or
    /// `CONFIG SET`.
    ///
    /// ```no_run
    /// use giong_redis::cmd;
    /// # async fn f(cluster: &giong_redis::Cluster) -> Result<(), giong_redis::Error> {
    /// let keys: Vec<i64> = cluster.query_all(&cmd("DBSIZE")).await?;
    /// let total: i64 = keys.iter().sum();
    /// # Ok(()) }
    /// ```
    ///
    /// Fails with the first error a node gives; the command may have run on
    /// the others.
    ///
    /// Not cancel safe, like [`query`](Self::query).
    pub async fn query_all<T: FromValue>(&self, cmd: &Cmd) -> Result<Vec<T>, Error> {
        check(cmd)?;
        let primaries = self.inner.map.borrow().primaries.clone();
        if primaries.is_empty() {
            self.inner.refresh_now().await?;
        }
        let primaries = self.inner.map.borrow().primaries.clone();
        let sends = primaries.iter().map(|node| async move {
            let client = node.client().await?;
            client.query_routed(cmd, false).await
        });
        let mut out = Vec::with_capacity(primaries.len());
        for r in join_all(sends.collect()).await {
            match r {
                Ok(v) => out.push(T::from_value(v)?),
                Err(e) => {
                    if matches!(e.kind(), ErrorKind::Connect | ErrorKind::Closed) {
                        self.inner.schedule_refresh();
                    }
                    return Err(e);
                }
            }
        }
        Ok(out)
    }

    /// Opens a connection of its own to the primary that serves `key`'s
    /// slot, for what cannot share one: blocking commands
    /// ([`Client::query_blocking`]) and optimistic transactions
    /// ([`Client::watch`]).
    ///
    /// ```no_run
    /// use giong_redis::cmd;
    /// # async fn f(cluster: &giong_redis::Cluster) -> Result<(), giong_redis::Error> {
    /// let mut conn = cluster.client_for("jobs").await?;
    /// let job: Option<(String, String)> =
    ///     conn.query_blocking(&cmd("BLPOP").arg("jobs").arg(5)).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// The connection is to that node only: a key that moves to another
    /// node after it opened is answered with a `MOVED` error.
    ///
    /// Cancel safe: if the future is dropped, the connection being opened
    /// is closed.
    pub async fn client_for(&self, key: impl ToArg) -> Result<Client, Error> {
        let mut buf = Vec::new();
        crate::value::write_bulk(&mut buf, &key);
        let slot = slot::slot(bulk_body(&buf));
        let mut tries = 0;
        loop {
            let e = match self.inner.route(slot) {
                Some(node) => match node.grants.run(Client::connect(&node.config)).await {
                    Ok(client) => return Ok(client),
                    Err(e) => e,
                },
                None => unserved(slot),
            };
            self.inner.try_again(e, false, &mut tries).await?;
        }
    }

    /// How many primaries serve slots, as last read.
    pub fn primaries(&self) -> usize {
        self.inner.map.borrow().primaries.len()
    }

    commands!();
}

impl std::fmt::Debug for Cluster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let map = self.inner.map.borrow();
        f.debug_struct("Cluster")
            .field(
                "primaries",
                &map.primaries
                    .iter()
                    .map(|n| n.addr.to_string())
                    .collect::<Vec<_>>(),
            )
            .field("commands_known", &self.inner.keys.len())
            .finish()
    }
}

/// Refuses what cannot be sent to a cluster on shared connections, on top
/// of what a [`Client`] refuses.
fn check(cmd: &Cmd) -> Result<(), Error> {
    cmd.check(false, false)?;
    match cmd.name() {
        "ASKING" | "READONLY" | "READWRITE" => Err(Error::command(format!(
            "{} changes how the node treats the connection for the commands of every task \
             sharing it; Cluster sends ASKING itself when a slot is being moved, and reads from \
             primaries",
            cmd.name()
        ))),
        _ => Ok(()),
    }
}

/// The bytes of one RESP bulk string, written by `write_bulk`.
fn bulk_body(buf: &[u8]) -> &[u8] {
    let start = buf.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
    &buf[start..buf.len().saturating_sub(2).max(start)]
}

/// The slot an atomic pipeline runs in: that of all its keys.
fn one_slot(pipe: &Pipeline, slots: &[Option<u16>]) -> Result<Option<u16>, Error> {
    let mut found: Option<(usize, u16)> = None;
    for (i, s) in slots.iter().enumerate() {
        let Some(s) = *s else { continue };
        match found {
            None => found = Some((i, s)),
            Some((j, f)) if f != s => {
                return Err(Error::new(
                    ErrorKind::CrossSlot,
                    format!(
                        "the atomic pipeline's commands {} ({}) and {} ({}) use keys in hash \
                         slots {f} and {s}, and a transaction runs on one node; nothing was sent. \
                         Give the keys a common hash tag, as {{user:42}}:cart and \
                         {{user:42}}:orders, or drop .atomic() so that the pipeline may span \
                         slots",
                        j + 1,
                        pipe.commands()[j].name(),
                        i + 1,
                        pipe.commands()[i].name(),
                    ),
                ))
            }
            Some(_) => {}
        }
    }
    Ok(found.map(|(_, s)| s))
}

fn unserved(slot: u16) -> Error {
    Error::new(
        ErrorKind::Cluster,
        format!(
            "no node of the cluster serves hash slot {slot}, even after reading the slot map \
             again: the cluster is down or being changed (CLUSTER INFO shows its state). Try \
             again later"
        ),
    )
}

/// A key as text for messages, cut if long.
fn show(key: &[u8]) -> String {
    let s = String::from_utf8_lossy(&key[..key.len().min(64)]);
    if key.len() > 64 {
        format!("{s}...")
    } else {
        s.into_owned()
    }
}

/// Waits a little longer each try: 25, 50, 100, 200, 400 ms.
async fn backoff(tries: u32) {
    giong::time::sleep(Duration::from_millis(25 << tries.saturating_sub(1).min(4))).await;
}

/// Connects to a seed and reads the slot map and the command table.
async fn first_contact(
    seed: &Config,
) -> Result<(Client, Vec<topology::SlotRange>, KeyTable), Error> {
    let client = Client::connect(seed).await?;
    let pipe = Pipeline::new()
        .add(cmd("CLUSTER").arg("SLOTS"))
        .add(cmd("COMMAND"));
    let replies: Vec<Value> = client.pipeline(&pipe).await?;
    let mut replies = replies.into_iter();
    let slots = replies.next().unwrap_or(Value::Nil);
    let commands = replies.next().unwrap_or(Value::Nil);
    let asked = host_of(seed);
    let ranges = match &slots {
        Value::Error(e) => {
            return Err(Error::with_server(
                ErrorKind::Config,
                format!(
                    "the server at {} is not part of a Redis Cluster (CLUSTER SLOTS failed); \
                     connect to it with Client::connect, or give a node of the cluster",
                    seed.target()
                ),
                e.clone(),
            ))
        }
        v => topology::parse_slots(v, &asked).ok_or_else(|| {
            Error::protocol(format!(
                "the answer of {} to CLUSTER SLOTS is not a slot map",
                seed.target()
            ))
        })?,
    };
    // Without the table (an ACL that forbids COMMAND), every command goes
    // to any node and is redirected: slower, still right.
    let keys = KeyTable::parse(&commands);
    Ok((client, ranges, keys))
}

fn host_of(config: &Config) -> String {
    match &config.host {
        Host::Tcp(h) => h.clone(),
        Host::Unix(p) => p.display().to_string(),
    }
}

impl Inner {
    /// Puts a new slot map in place, keeping the connections of the nodes
    /// that are still in it.
    fn install(&self, ranges: Vec<topology::SlotRange>) {
        let mut map = self.map.borrow_mut();
        let mut slots = vec![UNSERVED; SLOTS].into_boxed_slice();
        let mut primaries: Vec<Rc<Node>> = Vec::new();
        for r in ranges {
            let i = match primaries.iter().position(|n| n.addr == r.primary) {
                Some(i) => i,
                None => {
                    let node = map
                        .primaries
                        .iter()
                        .chain(&map.others)
                        .find(|n| n.addr == r.primary)
                        .cloned()
                        .unwrap_or_else(|| {
                            Node::new(r.primary.clone(), &self.template, &self.grants)
                        });
                    primaries.push(node);
                    primaries.len() - 1
                }
            };
            slots[usize::from(r.start)..=usize::from(r.end)].fill(i as u16);
        }
        map.slots = slots;
        map.primaries = primaries;
        map.others.clear();
    }

    /// The node at `addr`, if the map knows it.
    fn known(&self, addr: &Addr) -> Option<Rc<Node>> {
        let map = self.map.borrow();
        map.primaries
            .iter()
            .chain(&map.others)
            .find(|n| n.addr == *addr)
            .cloned()
    }

    /// The node at `addr`, where `from` redirected a command to over
    /// `client`, or `None` when that is no node of the cluster.
    ///
    /// The address is not taken from the redirection, which is a text that
    /// whoever sends a script can write (`redis.error_reply('MOVED 0
    /// 192.0.2.1:6379')`), and a connection sends the password first thing.
    /// It has to be known, or else `from`, which is known, has to list it.
    async fn listed(
        &self,
        addr: Addr,
        from: &Node,
        client: &Client,
    ) -> Result<Option<Rc<Node>>, Error> {
        if let Some(node) = self.known(&addr) {
            return Ok(Some(node));
        }
        let ask = Pipeline::new()
            .add(cmd("CLUSTER").arg("SLOTS"))
            .add(cmd("CLUSTER").arg("NODES"));
        let (slots, nodes): (Value, Value) = client.pipeline(&ask).await?;
        if !topology::lists(&slots, &nodes, &addr, &from.addr.host) {
            return Ok(None);
        }
        // Another command may have met it since.
        Ok(Some(self.known(&addr).unwrap_or_else(|| {
            let node = Node::new(addr, &self.template, &self.grants);
            self.map.borrow_mut().others.push(node.clone());
            node
        })))
    }

    /// The primary serving `slot`, as last read.
    fn route(&self, slot: u16) -> Option<Rc<Node>> {
        let map = self.map.borrow();
        let i = map.slots[usize::from(slot)];
        map.primaries.get(usize::from(i)).cloned()
    }

    /// A primary for a command without keys, in turn.
    fn any(&self) -> Option<Rc<Node>> {
        let map = self.map.borrow();
        if map.primaries.is_empty() {
            return None;
        }
        let i = self.next_any.get() % map.primaries.len();
        self.next_any.set(i + 1);
        Some(map.primaries[i].clone())
    }

    /// A `MOVED` redirection: the slot is served by `node` from now on.
    fn moved(self: &Rc<Self>, slot: u16, node: Rc<Node>) {
        {
            let mut map = self.map.borrow_mut();
            let i = match map.primaries.iter().position(|n| Rc::ptr_eq(n, &node)) {
                Some(i) => i,
                None => {
                    map.others.retain(|n| !Rc::ptr_eq(n, &node));
                    map.primaries.push(node);
                    map.primaries.len() - 1
                }
            };
            map.slots[usize::from(slot)] = i as u16;
        }
        self.schedule_refresh();
    }

    /// The hash slot of a command's keys, `None` without keys.
    async fn slot_of(self: &Rc<Self>, cmd: &Cmd) -> Result<Option<u16>, Error> {
        let mut args: Vec<&[u8]> = Vec::with_capacity(4);
        args.push(cmd.name().as_bytes());
        args.extend(cmd.rest());
        let owned;
        let mut keys: Vec<&[u8]> = Vec::new();
        match self.keys.info(&args) {
            // A command the server did not list: the node that gets it
            // redirects it if it has to.
            None | Some(KeyInfo::None) => return Ok(None),
            Some(KeyInfo::Server) => {
                owned = self.server_keys(cmd).await?;
                keys.extend(owned.iter().map(Vec::as_slice));
            }
            Some(info) => {
                if keys::for_each_key(info, &args, |key| keys.push(key)).is_err() {
                    // Arguments the server refuses: any node says so.
                    return Ok(None);
                }
            }
        }
        let mut first: Option<(&[u8], u16)> = None;
        for key in keys {
            let s = slot::slot(key);
            match first {
                None => first = Some((key, s)),
                Some((k, f)) if f != s => {
                    return Err(Error::new(
                        ErrorKind::CrossSlot,
                        format!(
                            "the keys of {} are in different hash slots of the cluster ({} in \
                             slot {f}, {} in slot {s}), and no node can run it; nothing was sent. \
                             Give keys used together a common hash tag, as {{user:42}}:cart and \
                             {{user:42}}:orders, or send one command per key in a Pipeline, \
                             which may span slots",
                            cmd.name(),
                            show(k),
                            show(key),
                        ),
                    ))
                }
                Some(_) => {}
            }
        }
        Ok(first.map(|(_, s)| s))
    }

    /// Asks a node which arguments of a command are keys (`COMMAND
    /// GETKEYS`), for a server whose table cannot say (Redis 6).
    async fn server_keys(self: &Rc<Self>, c: &Cmd) -> Result<Vec<Vec<u8>>, Error> {
        let getkeys = cmd("COMMAND").arg("GETKEYS").arg(c.name()).args(c.rest());
        match self.run(None, &Request::Cmd(&getkeys)).await {
            Ok(v) => Vec::<Vec<u8>>::from_value(v),
            // Arguments the server refuses: any node says so.
            Err(e) if e.kind() == ErrorKind::Server => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Sends a request to the node that serves `slot` (any primary for
    /// `None`), following redirections.
    async fn run(self: &Rc<Self>, slot: Option<u16>, req: &Request<'_>) -> Result<Value, Error> {
        let home = || slot.map_or(Target::Any, Target::Slot);
        let mut target = home();
        let mut tries = 0;
        loop {
            let (node, asking) = match &target {
                Target::Slot(s) => (self.route(*s), false),
                Target::Any => (self.any(), false),
                Target::Ask(node) => (Some(node.clone()), true),
            };
            let Some(node) = node else {
                let e = match slot {
                    Some(s) => unserved(s),
                    None => Error::new(
                        ErrorKind::Cluster,
                        "no primary of the cluster is known, even after reading the slot map \
                         again; try again later",
                    ),
                };
                self.try_again(e, false, &mut tries).await?;
                continue;
            };
            let client = match node.client().await {
                Ok(c) => c,
                Err(e) => {
                    // Nothing was sent.
                    self.try_again(e, slot.is_none(), &mut tries).await?;
                    target = home();
                    continue;
                }
            };
            let e = match req.send(&client, asking).await {
                Err(e) if e.kind() == ErrorKind::Server => e,
                Err(e) => {
                    if e.kind() == ErrorKind::Closed {
                        // In flight when the connection broke: it may have
                        // run, so it is not sent again. The node may be
                        // gone.
                        self.schedule_refresh();
                    }
                    return Err(e);
                }
                ok => return ok,
            };
            let redirect = |e: &Error| {
                topology::parse_redirect(e.server().map_or("", |s| s.message()), &node.addr.host)
            };
            target = match e.server_code() {
                Some(code @ ("MOVED" | "ASK")) => {
                    let Some((s, addr)) = redirect(&e) else {
                        return Err(e);
                    };
                    match self.listed(addr, &node, &client).await {
                        Ok(Some(to)) if code == "ASK" => Target::Ask(to),
                        Ok(Some(to)) => {
                            self.moved(s, to);
                            Target::Slot(s)
                        }
                        // Not from the cluster, or no longer true.
                        Ok(None) => return Err(e),
                        // The node went away before it could say. It did
                        // not run the command.
                        Err(_) => {
                            backoff(tries + 1).await;
                            let _ = self.refresh_now().await;
                            home()
                        }
                    }
                }
                Some("TRYAGAIN") => {
                    backoff(tries + 1).await;
                    home()
                }
                Some("CLUSTERDOWN") => {
                    backoff(tries + 1).await;
                    let _ = self.refresh_now().await;
                    home()
                }
                _ => return Err(e),
            };
            if tries >= MAX_REDIRECTS {
                return Err(Error::with_server(
                    ErrorKind::Cluster,
                    format!(
                        "the command was redirected or tried again {} times without being \
                         served: the cluster is being changed. Try again later",
                        MAX_REDIRECTS + 1
                    ),
                    e.server().cloned().expect("a server error"),
                ));
            }
            tries += 1;
        }
    }

    /// Sends a pipeline that is not atomic, its commands grouped by node,
    /// every group at once, and puts the replies back in order.
    async fn spread(
        self: &Rc<Self>,
        pipe: &Pipeline,
        slots: &[Option<u16>],
    ) -> Result<Vec<Value>, Error> {
        let cmds = pipe.commands();
        let mut tries = 0;
        let mut replies = loop {
            // The node of each command; commands without keys go with the
            // first command's node.
            let mut groups: Vec<(Rc<Node>, Vec<usize>)> = Vec::new();
            let mut missing = None;
            for (i, s) in slots.iter().enumerate() {
                let node = match s {
                    Some(s) => self.route(*s),
                    None => groups.first().map(|g| g.0.clone()).or_else(|| self.any()),
                };
                let Some(node) = node else {
                    missing = Some(s.unwrap_or(0));
                    break;
                };
                match groups.iter_mut().find(|g| Rc::ptr_eq(&g.0, &node)) {
                    Some(g) => g.1.push(i),
                    None => groups.push((node, vec![i])),
                }
            }
            let mut clients = Vec::with_capacity(groups.len());
            let mut failed = missing.map(|s| (unserved(s), false));
            if failed.is_none() {
                for (node, of) in &groups {
                    match node.client().await {
                        Ok(c) => clients.push(c),
                        Err(e) => {
                            failed = Some((e, of.iter().all(|&i| slots[i].is_none())));
                            break;
                        }
                    }
                }
            }
            if let Some((e, any)) = failed {
                self.try_again(e, any, &mut tries).await?;
                continue;
            }
            let parts: Vec<Pipeline> = if groups.len() == 1 {
                Vec::new()
            } else {
                groups
                    .iter()
                    .map(|(_, idx)| {
                        idx.iter()
                            .fold(Pipeline::new(), |p, &i| p.add(cmds[i].clone()))
                    })
                    .collect()
            };
            let sends = clients.iter().enumerate().map(|(g, client)| {
                let part = if parts.is_empty() { pipe } else { &parts[g] };
                client.pipeline_routed(part, false)
            });
            let mut replies: Vec<Option<Value>> = vec![None; cmds.len()];
            for (g, r) in join_all(sends.collect()).await.into_iter().enumerate() {
                let value = match r {
                    Ok(v) => v,
                    Err(e) => {
                        if e.kind() == ErrorKind::Closed {
                            self.schedule_refresh();
                        }
                        return Err(e);
                    }
                };
                let Value::Array(values) = value else {
                    return Err(Error::protocol("a pipeline's replies are not an array"));
                };
                for (&i, v) in groups[g].1.iter().zip(values) {
                    replies[i] = Some(v);
                }
            }
            break replies
                .into_iter()
                .map(|v| v.unwrap_or(Value::Nil))
                .collect::<Vec<_>>();
        };
        // Commands a node sent elsewhere: sent there now, one by one, in
        // order.
        for i in 0..replies.len() {
            let Value::Error(e) = &replies[i] else {
                continue;
            };
            match e.code() {
                // To a node that is known, at once. Elsewhere `run` meets
                // the redirection again, and checks where it leads.
                "MOVED" => {
                    let to = topology::parse_redirect(e.message(), "");
                    if let Some((s, node)) = to.and_then(|(s, a)| Some((s, self.known(&a)?))) {
                        self.moved(s, node);
                    }
                }
                "ASK" | "TRYAGAIN" | "CLUSTERDOWN" => {}
                _ => continue,
            }
            replies[i] = match self.run(slots[i], &Request::Cmd(&cmds[i])).await {
                Ok(v) => v,
                Err(e) => match e.server() {
                    Some(s) if e.kind() == ErrorKind::Server => Value::Error(s.clone()),
                    _ => return Err(e),
                },
            };
        }
        Ok(replies)
    }

    /// After a node that could not be reached, before anything was sent: waits
    /// and reads the slot map again, for one more try, or gives the error
    /// back after the last one. A refusal by a grant stays one however long
    /// one waits: only a command that `any` node will do for goes on, to the
    /// next.
    async fn try_again(self: &Rc<Self>, e: Error, any: bool, tries: &mut u32) -> Result<(), Error> {
        let refused = giong::grant::is_refusal(&e);
        if refused && !any {
            // The slot may be served by another node by now.
            self.schedule_refresh();
            return Err(e);
        }
        if *tries >= MAX_REDIRECTS {
            return Err(e);
        }
        *tries += 1;
        if !refused {
            backoff(*tries).await;
            let _ = self.refresh_now().await;
        }
        Ok(())
    }

    /// Reads the slot map again in the background, unless that was done a
    /// moment ago or is being done.
    fn schedule_refresh(self: &Rc<Self>) {
        {
            let r = self.refresh.borrow();
            if r.running || r.last.is_some_and(|t| t.elapsed() < REFRESH_SPACING) {
                return;
            }
        }
        self.start_refresh();
    }

    /// Reads the slot map again, or waits for the read under way.
    async fn refresh_now(self: &Rc<Self>) -> Result<(), Error> {
        let done = self.start_refresh();
        // No longer than the timeouts of the connections it is asked on.
        poll_fn(|cx| {
            let mut r = self.refresh.borrow_mut();
            if r.done != done {
                return Poll::Ready(());
            }
            r.waiters.push(giong::companion::kept_waker(cx.waker()));
            Poll::Pending
        })
        .await;
        match &self.refresh.borrow().error {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    /// Has the slot map read again, unless that is being done. Returns how
    /// many reads ended before.
    fn start_refresh(self: &Rc<Self>) -> u64 {
        let done = {
            let mut r = self.refresh.borrow_mut();
            if r.running {
                return r.done;
            }
            r.running = true;
            r.done
        };
        // The map is every task's: read in a task of its own, not in the one
        // that met the redirection, whose future may not be polled again, and
        // neither in the budget nor under the grants of that one.
        let mut ending = Ending {
            inner: self.clone(),
            error: Some(Error::new(
                ErrorKind::Cluster,
                "reading the slot map of the cluster was cut off",
            )),
        };
        let read = async move {
            ending.error = ending.inner.read_map().await.err();
            drop(ending);
        };
        let read = || giong::budget::outside(|| giong::spawn(read));
        drop(self.grants.call(read));
        done
    }

    /// Asks the known primaries, then the seeds, for the slot map.
    async fn read_map(&self) -> Result<(), Error> {
        let mut last = None;
        let primaries = self.map.borrow().primaries.clone();
        for node in &primaries {
            let client = match node.client().await {
                Ok(c) => c,
                Err(e) => {
                    last = Some(e);
                    continue;
                }
            };
            match self.slots_from(&client, &node.addr.host).await {
                Ok(()) => return Ok(()),
                Err(e) => last = Some(e),
            }
        }
        for seed in &self.seeds {
            match self.grants.run(Client::connect(seed)).await {
                Ok(client) => match self.slots_from(&client, &host_of(seed)).await {
                    Ok(()) => return Ok(()),
                    Err(e) => last = Some(e),
                },
                Err(e) => last = Some(e),
            }
        }
        Err(Error::new(
            ErrorKind::Cluster,
            format!(
                "no node of the cluster gave its slot map (CLUSTER SLOTS): {}",
                last.map_or_else(|| "none is known".to_owned(), |e| e.to_string())
            ),
        ))
    }

    async fn slots_from(&self, client: &Client, asked: &str) -> Result<(), Error> {
        let reply: Value = client.query(&cmd("CLUSTER").arg("SLOTS")).await?;
        let ranges = topology::parse_slots(&reply, asked)
            .ok_or_else(|| Error::protocol("the answer to CLUSTER SLOTS is not a slot map"))?;
        if ranges.is_empty() {
            return Err(Error::new(
                ErrorKind::Cluster,
                "a node answered CLUSTER SLOTS with no slots: it is not (or no longer) part of \
                 the cluster",
            ));
        }
        self.install(ranges);
        Ok(())
    }
}

/// Ends a read of the slot map, also when the task doing it is dropped.
struct Ending {
    inner: Rc<Inner>,
    /// Why it failed: it was cut off, unless it gets to its end.
    error: Option<Error>,
}

impl Drop for Ending {
    fn drop(&mut self) {
        let mut r = self.inner.refresh.borrow_mut();
        r.running = false;
        r.error = self.error.take();
        r.done += 1;
        r.last = Some(Instant::now());
        for w in r.waiters.drain(..) {
            crate::wake(w);
        }
    }
}

/// Runs futures together and returns their outputs in order.
async fn join_all<F: Future>(futures: Vec<F>) -> Vec<F::Output> {
    let mut futures: Vec<Pin<Box<F>>> = futures.into_iter().map(Box::pin).collect();
    let mut outputs: Vec<Option<F::Output>> = futures.iter().map(|_| None).collect();
    poll_fn(|cx| {
        let mut pending = false;
        for (f, out) in futures.iter_mut().zip(outputs.iter_mut()) {
            if out.is_none() {
                match f.as_mut().poll(cx) {
                    Poll::Ready(v) => *out = Some(v),
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    outputs
        .into_iter()
        .map(|o| o.expect("every future finished"))
        .collect()
}

/// The checks of the `cluster` fuzz target ([`crate::fuzzing`]): `reply`
/// read as a command table and a slot map, `line` (words split on spaces)
/// as a command and as a redirection.
#[cfg(any(test, fuzzing))]
pub(crate) fn check_parsers(reply: &Value, line: &[u8]) {
    let table = KeyTable::parse(reply);
    let mut words: Vec<Vec<u8>> = line.split(|&b| b == b' ').map(<[u8]>::to_vec).collect();
    if let Some(name) = words.first_mut() {
        name.make_ascii_uppercase();
    }
    let args: Vec<&[u8]> = words.iter().map(Vec::as_slice).collect();
    if let Some(info) = table.info(&args) {
        let _ = keys::for_each_key(info, &args, |key| {
            assert!(
                args[1..].iter().any(|a| std::ptr::eq(*a, key)),
                "a key that is not an argument"
            );
        });
    }
    if let Some(ranges) = topology::parse_slots(reply, "seed") {
        for r in ranges {
            assert!(r.start <= r.end && usize::from(r.end) < SLOTS);
            assert!(!r.primary.host.is_empty());
        }
    }
    if let Ok(text) = std::str::from_utf8(line) {
        if let Some((slot, addr)) = topology::parse_redirect(text, "seed") {
            assert!(usize::from(slot) < SLOTS && !addr.host.is_empty());
        }
    }
    for key in &args {
        assert!(usize::from(slot::slot(key)) < SLOTS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_body_reads_one_argument() {
        let mut buf = Vec::new();
        crate::value::write_bulk(&mut buf, &"user:{42}");
        assert_eq!(bulk_body(&buf), b"user:{42}");
        let mut buf = Vec::new();
        crate::value::write_bulk(&mut buf, &"");
        assert_eq!(bulk_body(&buf), b"");
        let mut buf = Vec::new();
        crate::value::write_bulk(&mut buf, &12345u64);
        assert_eq!(bulk_body(&buf), b"12345");
    }

    #[test]
    fn an_opening_that_is_cut_off_ends_the_wait_for_it() {
        giong::block_on(async {
            let addr = Addr {
                host: "127.0.0.1".to_owned(),
                port: 1,
            };
            let config = Config::from_url("redis://127.0.0.1").unwrap();
            let node = Node::new(addr, &config, &MadeUnder::new());
            // As when its task panics.
            node.conn.borrow_mut().opening = true;
            let opening = Opening { node: node.clone() };
            giong::spawn(async move { drop(opening) });
            let waits = giong::time::timeout(Duration::from_secs(30), node.client());
            let ended = waits.await.expect("held up by an opening that ended");
            assert_eq!(ended.err().unwrap().kind(), ErrorKind::Connect);
        });
    }

    #[test]
    fn atomic_pipelines_need_one_slot() {
        let pipe = Pipeline::new()
            .add(cmd("SET").arg("a").arg(1))
            .add(cmd("PING"))
            .add(cmd("SET").arg("b").arg(1));
        let e = one_slot(&pipe, &[Some(1), None, Some(2)]).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::CrossSlot);
        assert!(
            e.to_string().contains("commands 1 (SET) and 3 (SET)"),
            "{e}"
        );
        assert_eq!(one_slot(&pipe, &[Some(7), None, Some(7)]).unwrap(), Some(7));
        assert_eq!(one_slot(&pipe, &[None, None, None]).unwrap(), None);
    }

    #[test]
    fn refuses_connection_state_commands() {
        for name in ["ASKING", "READONLY", "readwrite"] {
            let e = check(&cmd(name)).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Command);
        }
        assert!(check(&cmd("GET").arg("k")).is_ok());
    }
}
