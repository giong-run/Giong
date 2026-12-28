//! One connection, shared by the tasks of a worker: their commands are
//! written together and the replies matched to them in order.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::net::Shutdown;
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use giong::time::{Instant, Sleep};

use crate::cmd::{cmd, Cmd, Pipeline};
use crate::commands::commands;
use crate::config::Config;
use crate::connect::{self, Server, Startup, Stream};
use crate::error::{Error, ErrorKind, ServerError};
use crate::resp::{Next, ReadBuf};
use crate::value::{FromValue, ToArg, Value};

/// Bytes of commands waiting to be written past which a new command waits
/// for the write loop to catch up, as when the server stops reading (a long
/// script): the buffer does not grow without bound, and a command that
/// cannot be queued within the response timeout fails without being sent.
const MAX_UNWRITTEN: usize = 16 << 20;

/// A connection to a Redis server.
///
/// ```no_run
/// use giong_redis::{Client, Config};
///
/// fn main() -> Result<(), giong_redis::Error> {
///     let config = Config::from_url("redis://localhost:6379")?;
///     giong::block_on(async {
///         let client = Client::connect(&config).await?;
///         client.set("greeting", "hello").await?;
///         let greeting: Option<String> = client.get("greeting").await?;
///         assert_eq!(greeting.as_deref(), Some("hello"));
///         Ok(())
///     })
/// }
/// ```
///
/// **Shared by many tasks.** Its methods take `&self`, so every task of a
/// worker can use one client (behind an `Rc`). Commands sent by different
/// tasks at the same time are written together and the server answers them
/// in order: one round trip, one system call, for all of them. This is
/// where most of the speed comes from, so share a client, or use a
/// [`Pool`](crate::Pool), rather than opening one per task.
///
/// For the same reason, commands that would change the connection for the
/// other tasks are refused with [`ErrorKind::Command`] before anything is
/// sent, with the way to do it instead: `MULTI`/`EXEC` (use
/// [`Pipeline::atomic`]), `WATCH` (use [`watch`](Self::watch)), `SELECT`
/// and `AUTH` (set in the [`Config`]), `SUBSCRIBE` (use
/// [`PubSub`](crate::PubSub)), and blocking commands such as `BLPOP` (use
/// [`query_blocking`](Self::query_blocking)).
///
/// The connection speaks RESP3, so it needs Redis 6 or later, or Valkey. A
/// client lives on the worker thread that opened it. Dropping it closes the
/// connection once the commands already sent have been written.
pub struct Client {
    conn: Rc<Conn>,
}

/// The state shared by a client and its two tasks.
struct Conn {
    stream: Stream,
    state: RefCell<State>,
    /// When the oldest unanswered command became the oldest; `None` with
    /// nothing in flight.
    head_since: Cell<Option<Instant>>,
    /// How many slots at the front of the queue are known not to be
    /// waiting for their deadline any more: timed out, or without one.
    expired: Cell<usize>,
    /// The server answered `READONLY`: it is a replica now, as the old
    /// primary becomes after a failover. A pool replaces the connection.
    readonly: Cell<bool>,
    config: Config,
    server: Server,
}

struct State {
    /// Commands waiting to be written.
    out: Vec<u8>,
    writer: Option<Waker>,
    /// One entry per command (or pipeline) sent, in order.
    queue: VecDeque<Rc<Slot>>,
    /// Why the connection stopped working, once it has.
    broken: Option<Error>,
    /// The client was dropped: write what is queued, then close.
    closing: bool,
    /// The read loop, parked with no deadline to watch: woken when a command
    /// with one is queued.
    reader: Option<Waker>,
    /// Tasks waiting for `out` to fall below [`MAX_UNWRITTEN`].
    room: Vec<Waker>,
}

/// What a slot waits for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// One command.
    One,
    /// The commands of a pipeline.
    Pipeline(usize),
    /// `MULTI`, the commands, `EXEC`.
    Atomic(usize),
    /// Replies nobody waits for.
    Discard(usize),
}

impl Shape {
    fn replies(self) -> usize {
        match self {
            Shape::One => 1,
            Shape::Pipeline(n) | Shape::Discard(n) => n,
            Shape::Atomic(n) => n + 2,
        }
    }
}

/// Commands in flight and what has arrived for them.
struct Slot {
    shape: Shape,
    /// A blocking command, sent with `query_blocking`.
    blocking: bool,
    /// When the reply is due: the response timeout after the command was
    /// queued. `None` for blocking commands and replies nobody waits for.
    ///
    /// Every connection has one response timeout, and commands are queued
    /// in order, so the deadlines in the queue only ever go up: one timer
    /// per connection, for the oldest, is enough.
    deadline: Option<Instant>,
    inner: RefCell<SlotInner>,
}

#[derive(Default)]
struct SlotInner {
    received: usize,
    /// The reply of a single command (`Shape::One`), kept without a `Vec`.
    one: Option<Value>,
    /// The replies of a pipeline.
    replies: Vec<Value>,
    /// A reply was too large.
    failed: Option<Error>,
    waker: Option<Waker>,
    /// Nobody waits for the outcome any more: replies are not kept.
    abandoned: bool,
    /// The deadline passed before the reply came.
    timed_out: bool,
    outcome: Option<Result<Value, Error>>,
}

/// Waits for a slot's outcome, `None` when its deadline passed first.
/// Dropping it lets the reader throw the replies away; the commands still
/// run.
struct Wait {
    slot: Rc<Slot>,
}

impl Future for Wait {
    type Output = Option<Result<Value, Error>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut inner = self.slot.inner.borrow_mut();
        if let Some(outcome) = inner.outcome.take() {
            return Poll::Ready(Some(outcome));
        }
        if inner.timed_out {
            return Poll::Ready(None);
        }
        match &inner.waker {
            Some(w) if giong::companion::wakes_same(w, cx.waker()) => {}
            _ => inner.waker = Some(giong::companion::kept_waker(cx.waker())),
        }
        Poll::Pending
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        let mut inner = self.slot.inner.borrow_mut();
        inner.abandoned = true;
        inner.one = None;
        inner.replies = Vec::new();
        inner.outcome = None;
    }
}

impl Client {
    /// Opens a connection and logs in (`HELLO 3`, then `SELECT` when
    /// [`Config::database`] is not 0).
    ///
    /// Fails with [`ErrorKind::Connect`] when the server cannot be reached
    /// within [`Config::connect_timeout`], and with [`ErrorKind::Auth`] when
    /// it refuses the credentials.
    ///
    /// # Panics
    ///
    /// Panics when called outside of a giong runtime.
    ///
    /// Cancel safe: if the future is dropped, the connection being opened is
    /// closed.
    pub async fn connect(config: &Config) -> Result<Client, Error> {
        let startup = connect::connect(config).await?;
        Ok(Self::start(startup, config.clone()))
    }

    fn start(startup: Startup, config: Config) -> Client {
        let Startup {
            stream,
            buf,
            server,
            at,
        } = startup;
        // With sentinels, the primary they named, for messages.
        let config = at.unwrap_or(config);
        let conn = Rc::new(Conn {
            stream,
            head_since: Cell::new(None),
            expired: Cell::new(0),
            readonly: Cell::new(false),
            config,
            server,
            state: RefCell::new(State {
                out: Vec::new(),
                writer: None,
                queue: VecDeque::new(),
                broken: None,
                closing: false,
                reader: None,
                room: Vec::new(),
            }),
        });
        giong::spawn(read_loop(conn.clone(), buf));
        giong::spawn(write_loop(conn.clone()));
        Client { conn }
    }

    /// Sends a command and converts its reply to `T`:
    ///
    /// ```no_run
    /// use giong_redis::cmd;
    /// # async fn f(client: &giong_redis::Client) -> Result<(), giong_redis::Error> {
    /// client.query::<()>(&cmd("SET").arg("job:9").arg("queued").arg("EX").arg(600)).await?;
    /// let ranks: Vec<(String, f64)> = client
    ///     .query(&cmd("ZRANGE").arg("leaders").arg(0).arg(9).arg("REV").arg("WITHSCORES"))
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// An error reply is returned as an [`ErrorKind::Server`] error with the
    /// server's code ([`Error::server_code`]). The reply must arrive within
    /// [`Config::response_timeout`].
    ///
    /// Not cancel safe: if the future is dropped, the command may still run on the
    /// server; the connection stays usable.
    pub async fn query<T: FromValue>(&self, cmd: &Cmd) -> Result<T, Error> {
        cmd.check(false, false)?;
        let value = self
            .conn
            .send(cmd.name(), Shape::One, true, |out| cmd.encode(out))
            .await?;
        T::from_value(value)
    }

    /// Sends a command the crate builds itself (the command methods), known
    /// to be safe on a shared connection.
    pub(crate) async fn query_raw<T: FromValue>(
        &self,
        name: &'static str,
        args: &[&dyn ToArg],
    ) -> Result<T, Error> {
        let value = self
            .conn
            .send(name, Shape::One, true, |out| {
                crate::cmd::encode_raw(out, name, args)
            })
            .await?;
        T::from_value(value)
    }

    /// Sends a command that may block until it returns, such as `BLPOP`,
    /// `BLMOVE` or `XREAD ... BLOCK`, without the response timeout: its own
    /// timeout argument bounds it.
    ///
    /// It takes `&mut self` because nothing else can run on the connection
    /// while the command blocks: use a connection the task has to itself,
    /// from [`Pool::take`](crate::Pool::take) or of its own.
    ///
    /// ```no_run
    /// use giong_redis::cmd;
    /// # async fn f(pool: &giong_redis::Pool) -> Result<(), giong_redis::Error> {
    /// let mut conn = pool.take().await?;
    /// let job: Option<(String, String)> =
    ///     conn.query_blocking(&cmd("BLPOP").arg("jobs").arg(5)).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// If this is dropped before the reply comes, the command keeps the
    /// connection blocked until the server answers; a pooled connection is
    /// then closed rather than given back.
    ///
    /// Not cancel safe: if the future is dropped, the command may still run, so
    /// a blocking pop may take an element whose reply is then thrown away, and
    /// the element is lost.
    pub async fn query_blocking<T: FromValue>(&mut self, cmd: &Cmd) -> Result<T, Error> {
        cmd.check(true, false)?;
        let value = self
            .conn
            .send(cmd.name(), Shape::One, false, |out| cmd.encode(out))
            .await?;
        T::from_value(value)
    }

    /// Sends the commands of a pipeline together and returns their replies
    /// as an array, converted to `T`: a tuple, a `Vec`, or `Vec<Value>` to
    /// see each command's error apart.
    ///
    /// ```no_run
    /// use giong_redis::{cmd, Pipeline};
    /// # async fn f(client: &giong_redis::Client) -> Result<(), giong_redis::Error> {
    /// let (visits, _): (i64, bool) = client
    ///     .pipeline(
    ///         &Pipeline::new()
    ///             .add(cmd("INCR").arg("visits"))
    ///             .add(cmd("EXPIRE").arg("visits").arg(60)),
    ///     )
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// An [atomic](Pipeline::atomic) pipeline is a transaction: see there.
    ///
    /// Not cancel safe, like [`query`](Self::query).
    pub async fn pipeline<T: FromValue>(&self, pipe: &Pipeline) -> Result<T, Error> {
        let atomic = pipe.is_atomic();
        pipe.check(atomic)?;
        if pipe.is_empty() {
            return T::from_value(Value::Array(Vec::new()));
        }
        let shape = if atomic {
            Shape::Atomic(pipe.len())
        } else {
            Shape::Pipeline(pipe.len())
        };
        let value = self
            .conn
            .send("the pipeline", shape, true, |out| pipe.encode(out, atomic))
            .await?;
        if atomic && matches!(value, Value::Nil) {
            // EXEC answers nil only when a watched key changed. Not
            // watched through a `Watch`, the commands did not run, and
            // saying so is the only safe answer.
            return Err(Error::new(
                ErrorKind::Server,
                "the transaction did not run: EXEC answered nil, as it does when a key WATCHed \
                 on this connection changed; use Client::watch for optimistic transactions",
            ));
        }
        T::from_value(value)
    }

    /// Watches keys for an optimistic transaction (`WATCH`): read them
    /// through the [`Watch`], then [`exec`](Watch::exec) a pipeline, which
    /// runs only if no other client changed them in between.
    ///
    /// ```no_run
    /// use giong_redis::{cmd, Pipeline};
    /// # async fn f(pool: &giong_redis::Pool) -> Result<(), giong_redis::Error> {
    /// let mut conn = pool.take().await?;
    /// loop {
    ///     let watch = conn.watch(&["stock:42"]).await?;
    ///     let stock: i64 = watch.query(&cmd("GET").arg("stock:42")).await?;
    ///     if stock == 0 {
    ///         break;
    ///     }
    ///     let pipe = Pipeline::new().add(cmd("SET").arg("stock:42").arg(stock - 1));
    ///     if watch.exec::<()>(&pipe).await?.is_some() {
    ///         break; // done; None means the key changed: try again
    ///     }
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// It takes `&mut self`, since `WATCH` holds for the whole connection:
    /// use a connection the task has to itself. Dropping the `Watch` without
    /// `exec` sends `UNWATCH`.
    ///
    /// Cancel safe: if the future is dropped, a `WATCH` it sent is undone with
    /// `UNWATCH`.
    pub async fn watch<K: ToArg>(&mut self, keys: &[K]) -> Result<Watch<'_>, Error> {
        if keys.is_empty() {
            return Err(Error::command("WATCH needs at least one key"));
        }
        let watch = cmd("WATCH").args(keys);
        // Made first, so that if this future is dropped once WATCH is
        // queued, or WATCH fails, the guard queues UNWATCH: a watch left
        // behind would make a later transaction on the connection, perhaps
        // another task's once a pool shares it, quietly not run.
        let guard = Watch {
            client: self,
            done: false,
        };
        guard
            .client
            .conn
            .send("WATCH", Shape::One, true, |out| watch.encode(out))
            .await?;
        Ok(guard)
    }

    /// Sends a command, after `ASKING` when `asking`, and returns its
    /// reply as it came; for a Redis Cluster, which checked it.
    #[cfg(feature = "cluster")]
    pub(crate) async fn query_routed(&self, cmd: &Cmd, asking: bool) -> Result<Value, Error> {
        self.conn
            .send_with(cmd.name(), Shape::One, true, asking, |out| cmd.encode(out))
            .await
    }

    /// A command the crate builds itself, after `ASKING` when `asking`.
    #[cfg(feature = "cluster")]
    pub(crate) async fn query_raw_routed(
        &self,
        name: &'static str,
        args: &[&dyn ToArg],
        asking: bool,
    ) -> Result<Value, Error> {
        self.conn
            .send_with(name, Shape::One, true, asking, |out| {
                crate::cmd::encode_raw(out, name, args)
            })
            .await
    }

    /// A pipeline that is not empty, checked, after `ASKING` when
    /// `asking`: the array of its replies, or `EXEC`'s.
    #[cfg(feature = "cluster")]
    pub(crate) async fn pipeline_routed(
        &self,
        pipe: &Pipeline,
        asking: bool,
    ) -> Result<Value, Error> {
        let atomic = pipe.is_atomic();
        let shape = if atomic {
            Shape::Atomic(pipe.len())
        } else {
            Shape::Pipeline(pipe.len())
        };
        self.conn
            .send_with("the pipeline", shape, true, asking, |out| {
                pipe.encode(out, atomic)
            })
            .await
    }

    /// The server's version, from its answer to `HELLO`.
    pub fn server_version(&self) -> &str {
        &self.conn.server.version
    }

    /// The server's name, from its answer to `HELLO`: `redis` or `valkey`.
    pub fn server_name(&self) -> &str {
        &self.conn.server.name
    }

    /// The connection's id on the server (`CLIENT ID`).
    pub fn connection_id(&self) -> i64 {
        self.conn.server.id
    }

    /// Whether the connection is closed. A closed client fails every
    /// command with [`ErrorKind::Closed`]; open a new one.
    pub fn is_closed(&self) -> bool {
        self.conn.state.borrow().broken.is_some()
    }

    /// The connection has been idle in a pool for a while: a TLS one gives
    /// back its record keys, built again on its next request.
    pub(crate) fn rest(&self) {
        self.conn.stream.idle();
    }

    /// Commands (and pipelines) sent and not answered yet.
    pub fn in_flight(&self) -> usize {
        self.conn.state.borrow().queue.len()
    }

    /// Whether a blocking command is in flight: one whose
    /// `query_blocking` was cancelled, since the task is still in it
    /// otherwise.
    pub(crate) fn is_blocked(&self) -> bool {
        self.conn.state.borrow().queue.iter().any(|s| s.blocking)
    }

    /// Whether the connection should be replaced rather than used again:
    /// the server answered `READONLY` (it became a replica).
    pub(crate) fn is_stale(&self) -> bool {
        self.conn.readonly.get()
    }

    /// Whether the connection goes to this host and port, as the sentinels
    /// name the primary.
    #[cfg(feature = "sentinel")]
    pub(crate) fn goes_to(&self, (host, port): &(String, u16)) -> bool {
        let config = &self.conn.config;
        matches!(&config.host, crate::config::Host::Tcp(h) if h.eq_ignore_ascii_case(host))
            && config.port == *port
    }

    /// When the oldest command in flight became the oldest, if there is one.
    pub(crate) fn head_since(&self) -> Option<Instant> {
        self.conn.head_since.get()
    }

    commands!();
}

impl Drop for Client {
    fn drop(&mut self) {
        let mut st = self.conn.state.borrow_mut();
        st.closing = true;
        if let Some(w) = st.writer.take() {
            crate::wake(w);
        }
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("server", &self.conn.config.target())
            .field("version", &self.conn.server.version)
            .field("connection_id", &self.conn.server.id)
            .field("in_flight", &self.in_flight())
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl Conn {
    /// Queues a command (or several) and waits for the outcome, within the
    /// response timeout when `timed`.
    ///
    /// Not an `async fn`: it would be a second future around
    /// [`send_with`](Self::send_with)'s, moved and polled for every command.
    fn send<'a>(
        &'a self,
        what: &'a str,
        shape: Shape,
        timed: bool,
        encode: impl FnOnce(&mut Vec<u8>) + 'a,
    ) -> impl Future<Output = Result<Value, Error>> + 'a {
        self.send_with(what, shape, timed, false, encode)
    }

    /// [`send`](Self::send), after `ASKING` when `asking`: a Redis Cluster
    /// node serves a slot it is importing to the next command after
    /// `ASKING` only, so the two are queued together, with nothing of
    /// another task in between.
    async fn send_with(
        &self,
        what: &str,
        shape: Shape,
        timed: bool,
        asking: bool,
        encode: impl FnOnce(&mut Vec<u8>),
    ) -> Result<Value, Error> {
        let _wait = giong::observe::wait(giong::observe::Wait::Query, "redis");
        if self.state.borrow().out.len() >= MAX_UNWRITTEN {
            self.wait_for_room(what).await?;
        }
        if asking {
            // Its `OK` is thrown away; queued with no await before the
            // command, so no other task's command comes in between.
            self.enqueue(Shape::Discard(1), false, |out| {
                out.extend_from_slice(b"*1\r\n$6\r\nASKING\r\n")
            })?;
        }
        let slot = self.enqueue(shape, !timed, encode)?;
        match (Wait { slot }).await {
            Some(outcome) => outcome,
            None => Err(Error::new(
                ErrorKind::Timeout,
                format!(
                    "{what} got no reply from {} within the response timeout of {:?}; it may \
                     still run. Raise Config::response_timeout, or look for slow commands with \
                     SLOWLOG GET",
                    self.config.target(),
                    self.config.response_timeout
                ),
            )),
        }
    }

    /// Waits, within the response timeout, until the commands waiting to be
    /// written fall below [`MAX_UNWRITTEN`] or the connection breaks.
    async fn wait_for_room(&self, what: &str) -> Result<(), Error> {
        let room = poll_fn(|cx| {
            let mut st = self.state.borrow_mut();
            if st.out.len() < MAX_UNWRITTEN || st.broken.is_some() {
                return Poll::Ready(());
            }
            st.room.push(giong::companion::kept_waker(cx.waker()));
            Poll::Pending
        });
        giong::time::timeout(self.config.response_timeout, room)
            .await
            .map_err(|_| {
                Error::new(
                    ErrorKind::Timeout,
                    format!(
                        "{what} could not be sent to {} within the response timeout of {:?}: {} \
                         MiB of commands are waiting to be written, so the server is not reading \
                         them (a long script, or it is stuck). It was not sent, so trying again is \
                         safe; SLOWLOG GET and CLIENT LIST show what the server is doing",
                        self.config.target(),
                        self.config.response_timeout,
                        MAX_UNWRITTEN >> 20
                    ),
                )
            })
    }

    fn enqueue(
        &self,
        shape: Shape,
        blocking: bool,
        encode: impl FnOnce(&mut Vec<u8>),
    ) -> Result<Rc<Slot>, Error> {
        let mut st = self.state.borrow_mut();
        if let Some(e) = &st.broken {
            return Err(Error::closed(format!(
                "the connection to {} is closed ({})",
                self.config.target(),
                e
            )));
        }
        // A panic while encoding (in a `ToArg`, which is user code) must
        // not leave half a command in the buffer: the next task's command
        // would be appended to it, and its reply go to the wrong command.
        let start = st.out.len();
        let mut unwind = Rewind {
            out: &mut st.out,
            start,
        };
        encode(unwind.out);
        unwind.start = usize::MAX;
        drop(unwind);
        let now = Instant::now();
        let discard = matches!(shape, Shape::Discard(_));
        // An absurd timeout that overflows the clock means none.
        let deadline = if blocking || discard {
            None
        } else {
            now.checked_add(self.config.response_timeout)
        };
        let slot = Rc::new(Slot {
            shape,
            blocking,
            deadline,
            inner: RefCell::new(SlotInner {
                abandoned: discard,
                ..SlotInner::default()
            }),
        });
        if st.queue.is_empty() {
            self.head_since.set(Some(now));
        }
        st.queue.push_back(slot.clone());
        if let Some(w) = st.writer.take() {
            crate::wake(w);
        }
        if deadline.is_some() {
            if let Some(w) = st.reader.take() {
                crate::wake(w);
            }
        }
        Ok(slot)
    }

    /// Breaks the connection: every command in flight fails with `err`.
    fn fail(&self, err: Error) {
        let slots = {
            let mut st = self.state.borrow_mut();
            if st.broken.is_some() {
                return;
            }
            st.broken = Some(err.clone());
            if let Some(w) = st.writer.take() {
                crate::wake(w);
            }
            for w in st.room.drain(..) {
                crate::wake(w);
            }
            std::mem::take(&mut st.queue)
        };
        self.head_since.set(None);
        self.expired.set(0);
        for slot in slots {
            let mut inner = slot.inner.borrow_mut();
            inner.outcome = Some(Err(err.clone()));
            if let Some(w) = inner.waker.take() {
                crate::wake(w);
            }
        }
        self.stream.shutdown(Shutdown::Both);
    }

    /// Fails the commands whose deadline has passed; returns the next
    /// deadline, if a command is still waiting for one.
    fn expire(&self, now: Instant) -> Option<Instant> {
        let st = self.state.borrow();
        let mut expired = self.expired.get();
        let mut next = None;
        while let Some(slot) = st.queue.get(expired) {
            match slot.deadline {
                Some(due) if due > now => {
                    next = Some(due);
                    break;
                }
                Some(_) => {
                    let mut inner = slot.inner.borrow_mut();
                    if !inner.abandoned {
                        // Its reply, when it comes, is thrown away.
                        inner.abandoned = true;
                        inner.timed_out = true;
                        inner.one = None;
                        inner.replies = Vec::new();
                        if let Some(w) = inner.waker.take() {
                            crate::wake(w);
                        }
                    }
                }
                None => {}
            }
            expired += 1;
        }
        self.expired.set(expired);
        next
    }

    /// Keeps the connection's timer on the oldest deadline still ahead,
    /// failing the commands whose deadline has passed. Called by the read
    /// loop before it waits.
    ///
    /// The timer is moved on lazily: when the command it was set for is
    /// answered, it stays where it was, and when it fires it is set for the
    /// oldest command waiting then. A busy connection so sets one timer
    /// per response timeout, not one per command.
    fn watch_deadlines(&self, timer: &mut Option<Sleep>, cx: &mut Context<'_>) {
        loop {
            if let Some(t) = timer.as_mut() {
                if Pin::new(t).poll(cx).is_pending() {
                    return;
                }
            }
            match self.expire(Instant::now()) {
                Some(due) => match timer.as_mut() {
                    Some(t) => t.reset(due),
                    None => *timer = Some(giong::time::sleep_until(due)),
                },
                None => {
                    *timer = None;
                    self.state.borrow_mut().reader = Some(giong::companion::kept_waker(cx.waker()));
                    return;
                }
            }
        }
    }

    /// Matches every whole reply in `buf` to the command it answers.
    fn process(&self, buf: &mut ReadBuf) -> Result<(), Error> {
        // The clock, read once for all the replies of this chunk.
        let mut now = None;
        loop {
            let next = buf.next(self.config.max_reply_size)?;
            match next {
                Next::Pending => return Ok(()),
                // Pub/Sub messages and tracking invalidations answer no
                // command, and a client has no use for them. One over the
                // limit is thrown away just the same: counted as a reply, it
                // would put every later reply against the wrong command.
                Next::Ready(n) if buf.is_push() => {
                    buf.skip(n);
                    continue;
                }
                Next::TooLarge { push: true } => continue,
                _ => {}
            }
            let slot = self
                .state
                .borrow()
                .queue
                .front()
                .cloned()
                .ok_or_else(|| Error::protocol("the server sent a reply nobody asked for"))?;
            let done = {
                let mut inner = slot.inner.borrow_mut();
                match next {
                    Next::Ready(n) if inner.abandoned => buf.skip(n),
                    Next::Ready(n) => {
                        let v = buf.take(n)?;
                        if let Value::Error(e) = &v {
                            if e.code() == "READONLY" {
                                self.readonly.set(true);
                            }
                        }
                        match slot.shape {
                            Shape::One => inner.one = Some(v),
                            shape => {
                                if inner.replies.capacity() == 0 {
                                    inner.replies.reserve_exact(shape.replies());
                                }
                                inner.replies.push(v);
                            }
                        }
                    }
                    Next::TooLarge { .. } => {
                        if inner.failed.is_none() && !inner.abandoned {
                            inner.failed = Some(Error::new(
                                ErrorKind::TooLarge,
                                format!(
                                    "a reply was larger than the limit of {} bytes and was thrown \
                                     away; raise Config::max_reply_size, or ask for less (SCAN, \
                                     GETRANGE, LRANGE with bounds)",
                                    self.config.max_reply_size
                                ),
                            ));
                        }
                    }
                    Next::Pending => unreachable!("handled above"),
                }
                inner.received += 1;
                inner.received == slot.shape.replies()
            };
            if done {
                self.complete(&slot, &mut now);
            }
        }
    }

    /// Takes the finished slot off the queue and hands its outcome over.
    fn complete(&self, slot: &Rc<Slot>, now: &mut Option<Instant>) {
        {
            let mut st = self.state.borrow_mut();
            st.queue.pop_front();
            self.expired.set(self.expired.get().saturating_sub(1));
            self.head_since
                .set((!st.queue.is_empty()).then(|| *now.get_or_insert_with(Instant::now)));
            if st.closing && st.queue.is_empty() {
                // The client is gone and the last reply came: the write
                // loop closes the connection.
                if let Some(w) = st.writer.take() {
                    crate::wake(w);
                }
            }
        }
        let mut inner = slot.inner.borrow_mut();
        if inner.abandoned {
            return;
        }
        let outcome = match (inner.failed.take(), inner.one.take()) {
            (Some(e), _) => Err(e),
            (None, Some(Value::Error(e))) => Err(server_error(e)),
            (None, Some(v)) => Ok(v),
            (None, None) => outcome(slot.shape, std::mem::take(&mut inner.replies)),
        };
        inner.outcome = Some(outcome);
        if let Some(w) = inner.waker.take() {
            crate::wake(w);
        }
    }
}

/// Cuts the output buffer back to `start` when dropped, unless `start` was
/// set to `usize::MAX` because the command was written whole.
struct Rewind<'a> {
    out: &'a mut Vec<u8>,
    start: usize,
}

impl Drop for Rewind<'_> {
    fn drop(&mut self) {
        self.out.truncate(self.start);
    }
}

/// An error reply as an error, with a hint for those that need one.
pub(crate) fn server_error(e: ServerError) -> Error {
    let hint = match e.code() {
        "MOVED" | "ASK" => {
            "the key is served by another node of a Redis Cluster: connect with Cluster::connect \
             (feature `cluster` of giong-redis), which sends each command to the node serving \
             its keys"
        }
        "READONLY" => {
            "the server is a replica, as the old primary becomes after a failover; a Pool \
             replaces the connection by itself (the next command opens a new one), a Client of \
             your own has to connect again, to the primary"
        }
        "NOSCRIPT" => "load the script with SCRIPT LOAD, or send it with EVAL",
        _ => "",
    };
    Error::with_server(ErrorKind::Server, hint, e)
}

/// The outcome of a pipeline's replies (a single command's is found in
/// `complete`).
fn outcome(shape: Shape, mut replies: Vec<Value>) -> Result<Value, Error> {
    match shape {
        // Not reached: `complete` finds a single command's reply itself.
        Shape::One => Err(Error::protocol("a reply went missing")),
        Shape::Pipeline(_) => Ok(Value::Array(replies)),
        Shape::Atomic(n) => {
            let exec = replies.pop().expect("EXEC's reply");
            if let Value::Error(e) = &replies[0] {
                return Err(server_error(e.clone()));
            }
            match exec {
                Value::Error(e) => {
                    // EXECABORT: say which command was refused.
                    let queued = replies[1..].iter().enumerate().find_map(|(i, r)| match r {
                        Value::Error(q) => Some((i + 1, q.clone())),
                        _ => None,
                    });
                    Err(match queued {
                        Some((i, q)) => Error::with_server(
                            ErrorKind::Server,
                            format!(
                                "the transaction did not run: the server refused command {i} \
                                 of {n} as it was queued"
                            ),
                            q,
                        ),
                        None => server_error(e),
                    })
                }
                v => Ok(v),
            }
        }
        Shape::Discard(_) => Ok(Value::Nil),
    }
}

async fn read_loop(conn: Rc<Conn>, mut buf: ReadBuf) {
    let mut timer = None;
    let err = loop {
        if let Err(e) = conn.process(&mut buf) {
            break e;
        }
        let received = {
            let mut recv = pin!(conn.stream.read_into(&mut buf));
            poll_fn(|cx| {
                if let Poll::Ready(r) = recv.as_mut().poll(cx) {
                    return Poll::Ready(r);
                }
                conn.watch_deadlines(&mut timer, cx);
                Poll::Pending
            })
            .await
        };
        match received {
            Ok(0) => {
                let closing = conn.state.borrow().closing;
                break Error::closed(if closing {
                    "the connection was closed".to_owned()
                } else {
                    format!(
                        "the server at {} closed the connection",
                        conn.config.target()
                    )
                });
            }
            Ok(_) => {}
            Err(e) => {
                break Error::io(
                    ErrorKind::Closed,
                    format!("reading from {} failed", conn.config.target()),
                    e,
                )
            }
        }
    };
    conn.fail(err);
}

async fn write_loop(conn: Rc<Conn>) {
    let mut spare = Vec::new();
    loop {
        let next = poll_fn(|cx| {
            let mut st = conn.state.borrow_mut();
            if st.broken.is_some() {
                return Poll::Ready(None);
            }
            if !st.out.is_empty() {
                for w in st.room.drain(..) {
                    crate::wake(w);
                }
                return Poll::Ready(Some(std::mem::replace(
                    &mut st.out,
                    std::mem::take(&mut spare),
                )));
            }
            if st.closing {
                return Poll::Ready(None);
            }
            st.writer = Some(giong::companion::kept_waker(cx.waker()));
            Poll::Pending
        })
        .await;
        let Some(data) = next else { break };
        let (written, mut data) = conn.stream.write_all(data).await;
        if let Err(e) = written {
            conn.fail(Error::io(
                ErrorKind::Closed,
                format!("writing to {} failed", conn.config.target()),
                e,
            ));
            return;
        }
        data.clear();
        spare = data;
    }
    if conn.state.borrow().closing {
        conn.stream.shutdown(Shutdown::Write);
        // The client was dropped, so nobody waits for a reply, but the
        // commands already sent still run (those whose callers gave up
        // too): wait for their replies, or for the server to close, then
        // close, within the response timeout. Waiting for the server alone
        // left the read task and the socket open for as long as a peer
        // kept its side open after the client's half-close.
        let drained = poll_fn(|cx| {
            let mut st = conn.state.borrow_mut();
            if st.broken.is_some() || st.queue.is_empty() {
                return Poll::Ready(());
            }
            st.writer = Some(giong::companion::kept_waker(cx.waker()));
            Poll::Pending
        });
        let _ = giong::time::timeout(conn.config.response_timeout, drained).await;
        conn.stream.shutdown(Shutdown::Both);
    }
}

/// Keys watched for an optimistic transaction, from [`Client::watch`].
///
/// Read through it with [`query`](Self::query), then
/// [`exec`](Self::exec) a pipeline. Dropping it without `exec` sends
/// `UNWATCH`.
pub struct Watch<'a> {
    client: &'a mut Client,
    done: bool,
}

impl Watch<'_> {
    /// Sends a command on the watching connection; see [`Client::query`].
    ///
    /// Not cancel safe, like [`Client::query`].
    pub async fn query<T: FromValue>(&self, cmd: &Cmd) -> Result<T, Error> {
        self.client.query(cmd).await
    }

    /// Runs the pipeline as a transaction (`MULTI` ... `EXEC`, whether or
    /// not it was made [atomic](Pipeline::atomic)) if no watched key
    /// changed since [`Client::watch`]: `Some` with `EXEC`'s array, or
    /// `None` when a key changed and nothing ran.
    ///
    /// Not cancel safe: if the future is dropped, the transaction may have run
    /// without the caller learning it.
    pub async fn exec<T: FromValue>(mut self, pipe: &Pipeline) -> Result<Option<T>, Error> {
        pipe.check(true)?;
        let done = &mut self.done;
        let value = self
            .client
            .conn
            .send("the transaction", Shape::Atomic(pipe.len()), true, |out| {
                pipe.encode(out, true);
                // Queued now: EXEC ends the watch whatever happens next. Until
                // then, given up as it waits for room, it is ended by `drop`.
                *done = true;
            })
            .await?;
        match value {
            Value::Nil => Ok(None),
            v => T::from_value(v).map(Some),
        }
    }
}

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        if !self.done {
            let unwatch = cmd("UNWATCH");
            // Queued ahead of anything the connection sends next.
            let _ = self
                .client
                .conn
                .enqueue(Shape::Discard(1), false, |out| unwatch.encode(out));
        }
    }
}

impl std::fmt::Debug for Watch<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watch")
            .field("client", &self.client)
            .finish()
    }
}

/// Drives a connection's reply matching with no socket, from a script read
/// out of `data`: commands of every shape are queued, their waiters dropped
/// or their deadlines passed at random points, and the replies a server
/// would send arrive cut anywhere, with push messages, attributes and
/// replies over the size limit among them. Every command must get its own
/// replies, each tagged with the command's number, or the error that is
/// due; and the connection must end with nothing in flight.
///
/// The `connection` fuzz target and a randomised test run it.
#[cfg(any(test, fuzzing))]
pub(crate) fn check_matching(data: &[u8]) {
    use std::time::Duration;

    use crate::fuzzing::cost;

    struct Script<'a>(&'a [u8], usize);

    impl Script<'_> {
        fn byte(&mut self) -> u8 {
            let b = self.0.get(self.1).copied().unwrap_or(0);
            self.1 += 1;
            b
        }

        fn below(&mut self, n: u8) -> u8 {
            self.byte() % n
        }

        fn done(&self) -> bool {
            self.1 >= self.0.len()
        }
    }

    /// What one reply is expected to become.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Expect {
        Int(i64),
        Error(i64),
        TooLarge,
    }

    /// Writes push messages and an attribute (maybe too large) in front of
    /// `body`, then `body`; returns whether the reply is over the limit.
    fn reply(s: &mut Script, out: &mut Vec<u8>, limit: usize, body: &[u8]) -> bool {
        for n in 0..s.below(4) {
            let mut push = Vec::new();
            if s.below(3) == 0 {
                attribute(s, &mut push, limit);
            }
            let size = if s.below(3) == 0 { limit } else { 3 };
            push.extend_from_slice(
                format!(">2\r\n+invalidate\r\n${size}\r\n{}\r\n", "k".repeat(size)).as_bytes(),
            );
            let _ = n;
            out.extend_from_slice(&push);
        }
        let start = out.len();
        if s.below(4) == 0 {
            attribute(s, out, limit);
        }
        out.extend_from_slice(body);
        cost(&out[start..]) > limit
    }

    fn attribute(s: &mut Script, out: &mut Vec<u8>, limit: usize) {
        let size = if s.below(2) == 0 { limit } else { 2 };
        out.extend_from_slice(
            format!("|1\r\n+ttl\r\n${size}\r\n{}\r\n", "a".repeat(size)).as_bytes(),
        );
    }

    struct Sent {
        shape: Shape,
        slot: Rc<Slot>,
        wait: Option<Wait>,
        expect: Vec<Expect>,
        timed: bool,
        timed_out: bool,
    }

    let mut s = Script(data, 0);
    let limit = 100 + usize::from(s.byte()) * 8;
    let config = Config::new()
        .max_reply_size(limit)
        .response_timeout(Duration::from_secs(1));
    let conn = Conn {
        stream: Stream::Detached,
        head_since: Cell::new(None),
        expired: Cell::new(0),
        readonly: Cell::new(false),
        config,
        server: Server::default(),
        state: RefCell::new(State {
            out: Vec::new(),
            writer: None,
            queue: VecDeque::new(),
            broken: None,
            closing: false,
            reader: None,
            room: Vec::new(),
        }),
    };
    let mut buf = ReadBuf::new();
    let mut stream = Vec::new();
    let mut fed = 0;
    let mut sent: Vec<Sent> = Vec::new();
    let in_flight = |conn: &Conn, slot: &Rc<Slot>| {
        conn.state
            .borrow()
            .queue
            .iter()
            .any(|q| Rc::ptr_eq(q, slot))
    };
    while !s.done() && sent.len() < 64 {
        match s.below(8) {
            0..=2 => {
                let n = usize::from(s.below(4));
                let (shape, blocking) = match s.below(6) {
                    0 => (Shape::Pipeline(n + 1), false),
                    1 => (Shape::Atomic(n), false),
                    2 => (Shape::Discard(n + 1), false),
                    3 => (Shape::One, true),
                    _ => (Shape::One, false),
                };
                let i = sent.len() as i64;
                let mut expect = Vec::new();
                let tag = |j: usize| i * 100 + j as i64;
                match shape {
                    Shape::Atomic(n) => {
                        let over = reply(&mut s, &mut stream, limit, b"+OK\r\n");
                        expect.push(if over {
                            Expect::TooLarge
                        } else {
                            Expect::Int(-1)
                        });
                        for _ in 0..n {
                            let over = reply(&mut s, &mut stream, limit, b"+QUEUED\r\n");
                            expect.push(if over {
                                Expect::TooLarge
                            } else {
                                Expect::Int(-1)
                            });
                        }
                        let mut exec = format!("*{n}\r\n").into_bytes();
                        for j in 0..n {
                            exec.extend_from_slice(format!(":{}\r\n", tag(j)).as_bytes());
                        }
                        let over = reply(&mut s, &mut stream, limit, &exec);
                        expect.push(if over {
                            Expect::TooLarge
                        } else {
                            Expect::Int(-1)
                        });
                    }
                    _ => {
                        for j in 0..shape.replies() {
                            let t = tag(j);
                            let (body, e) = match s.below(5) {
                                0 => (format!("-ERR t{t}\r\n"), Expect::Error(t)),
                                1 => (
                                    format!("${limit}\r\n{}\r\n", "v".repeat(limit)),
                                    Expect::TooLarge,
                                ),
                                _ => (format!(":{t}\r\n"), Expect::Int(t)),
                            };
                            let over = reply(&mut s, &mut stream, limit, body.as_bytes());
                            expect.push(if over { Expect::TooLarge } else { e });
                        }
                    }
                }
                let slot = conn
                    .enqueue(shape, blocking, |out| {
                        out.extend_from_slice(b"*1\r\n$4\r\nPING\r\n")
                    })
                    .expect("open");
                let discard = matches!(shape, Shape::Discard(_));
                sent.push(Sent {
                    shape,
                    wait: (!discard).then(|| Wait { slot: slot.clone() }),
                    slot,
                    expect,
                    timed: !blocking && !discard,
                    timed_out: false,
                });
            }
            3 => {
                if !sent.is_empty() {
                    let i = usize::from(s.byte()) % sent.len();
                    sent[i].wait = None;
                }
            }
            4 => {
                // Every deadline so far passes; none of those to come.
                conn.expire(Instant::now() + Duration::from_secs(5));
                for c in &mut sent {
                    if c.timed && c.wait.is_some() && in_flight(&conn, &c.slot) {
                        c.timed_out = true;
                    }
                }
            }
            _ => {
                let n = (usize::from(s.byte()) * 7 + 1).min(stream.len() - fed);
                buf.extend(&stream[fed..fed + n]);
                fed += n;
                conn.process(&mut buf).expect("well-formed replies");
            }
        }
    }
    buf.extend(&stream[fed..]);
    conn.process(&mut buf).expect("well-formed replies");
    assert!(conn.state.borrow().queue.is_empty(), "replies went missing");
    assert!(buf.is_empty(), "replies were left over");
    assert_eq!(conn.head_since.get(), None);

    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    for (i, c) in sent.iter_mut().enumerate() {
        let Some(wait) = c.wait.as_mut() else {
            continue;
        };
        let got = match Pin::new(wait).poll(&mut cx) {
            Poll::Ready(got) => got,
            Poll::Pending => panic!("command {i} got no outcome"),
        };
        let Some(got) = got else {
            assert!(c.timed_out, "command {i} timed out, but no deadline passed");
            continue;
        };
        assert!(!c.timed_out, "command {i} got {got:?} after its deadline");
        if c.expect.contains(&Expect::TooLarge) {
            let e = got.expect_err("too large");
            assert_eq!(e.kind(), ErrorKind::TooLarge, "command {i}: {e}");
            continue;
        }
        match c.shape {
            Shape::One => match (c.expect[0], got) {
                (Expect::Int(t), Ok(v)) => assert_eq!(v, Value::Int(t), "command {i}"),
                (Expect::Error(t), Err(e)) => {
                    assert_eq!(e.kind(), ErrorKind::Server);
                    assert!(e.to_string().contains(&format!("t{t}")), "command {i}: {e}");
                }
                (want, got) => panic!("command {i}: {got:?}, not {want:?}"),
            },
            Shape::Pipeline(_) => {
                let Ok(Value::Array(items)) = got else {
                    panic!("command {i}: {got:?}")
                };
                assert_eq!(items.len(), c.expect.len(), "command {i}");
                for (item, want) in items.iter().zip(&c.expect) {
                    match (want, item) {
                        (Expect::Int(t), Value::Int(v)) => assert_eq!(t, v, "command {i}"),
                        (Expect::Error(t), Value::Error(e)) => {
                            assert_eq!(e.to_string(), format!("ERR t{t}"), "command {i}")
                        }
                        (want, item) => panic!("command {i}: {item:?}, not {want:?}"),
                    }
                }
            }
            Shape::Atomic(n) => {
                let Ok(Value::Array(items)) = got else {
                    panic!("command {i}: {got:?}")
                };
                let want: Vec<Value> = (0..n)
                    .map(|j| Value::Int(i as i64 * 100 + j as i64))
                    .collect();
                assert_eq!(items, want, "command {i}");
            }
            Shape::Discard(_) => unreachable!("nobody waits"),
        }
    }
}

/// A waker that does nothing, for polling a future once.
#[cfg(any(test, fuzzing))]
fn noop_waker() -> Waker {
    struct Noop;
    impl std::task::Wake for Noop {
        fn wake(self: std::sync::Arc<Self>) {}
    }
    Waker::from(std::sync::Arc::new(Noop))
}
