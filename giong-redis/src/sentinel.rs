//! Finding the primary through Redis Sentinel: before each connection, the
//! sentinels are asked where the primary is, and the server found there is
//! checked to be one.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Poll, Waker};
use std::time::Duration;

use crate::cmd::{cmd, Cmd};
use crate::config::Config;
use crate::connect::{self, connect_error, Startup};
use crate::error::{Error, ErrorKind};
use crate::pubsub::PubSub;
use crate::secret::Wipe;
use crate::value::Value;

/// The port a sentinel listens on unless told otherwise.
const SENTINEL_PORT: u16 = 26379;

/// The least time a sentinel is given to answer, however many there are.
const LEAST_SHARE: Duration = Duration::from_millis(100);

/// The pause before the sentinels are asked again during a failover; it
/// doubles each round, up to `MAX_PAUSE`.
const FIRST_PAUSE: Duration = Duration::from_millis(25);
const MAX_PAUSE: Duration = Duration::from_secs(1);

/// The longest pause between attempts to subscribe to a sentinel's
/// failovers while it does not answer, and between questions to one that is
/// behind.
const WATCH_MAX_PAUSE: Duration = Duration::from_secs(5);

/// The sentinels to ask, and the master they watch.
pub(crate) struct Sentinels {
    master: String,
    addrs: Box<[String]>,
    /// The sentinel to ask first: the one that named the primary last time,
    /// or that a pool's watch believed last. Shared by every clone of the
    /// configuration.
    last: AtomicUsize,
}

impl Sentinels {
    pub(crate) fn new(master: &str, addrs: Vec<String>) -> Self {
        Self {
            master: master.to_owned(),
            addrs: addrs.into_boxed_slice(),
            last: AtomicUsize::new(0),
        }
    }

    /// For messages: `master "mymaster" (sentinels a:26379, b:26379)`.
    pub(crate) fn describe(&self) -> String {
        format!(
            "master {:?} (sentinels {})",
            self.master,
            self.addrs.join(", ")
        )
    }
}

impl fmt::Debug for Sentinels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sentinels")
            .field("master", &self.master)
            .field("addrs", &self.addrs)
            .finish()
    }
}

/// A sentinel's address: `host:port`, `host` or `[ipv6]:port`.
pub(crate) fn parse_addr(addr: &str) -> Result<(String, u16), Error> {
    let bad = |why: &str| {
        Error::config(format!(
            "the sentinel address {addr:?} given to Config::sentinels {why}; write host:port, \
             host (port {SENTINEL_PORT}) or [ipv6]:port"
        ))
    };
    let addr = addr.trim();
    let (host, port) = if let Some(v6) = addr.strip_prefix('[') {
        let (host, after) = v6
            .split_once(']')
            .ok_or_else(|| bad("is missing the closing ] of its IPv6 address"))?;
        match after {
            "" => (host, None),
            p => (
                host,
                Some(
                    p.strip_prefix(':')
                        .ok_or_else(|| bad("has something other than :port after ]"))?,
                ),
            ),
        }
    } else {
        match addr.rsplit_once(':') {
            // A bare IPv6 address: all of it is the host.
            Some((h, _)) if h.contains(':') => (addr, None),
            Some((h, p)) => (h, Some(p)),
            None => (addr, None),
        }
    };
    if host.is_empty() {
        return Err(bad("has no host"));
    }
    if host
        .bytes()
        .any(|b| b <= b' ' || b == b'/' || b == b'@' || b == b',')
    {
        return Err(bad("is not a host name or IP address"));
    }
    let port = match port {
        None => SENTINEL_PORT,
        Some(p) => p
            .parse()
            .ok()
            .filter(|&p| p != 0)
            .ok_or_else(|| bad("has a port that is not a number from 1 to 65535"))?,
    };
    Ok((host.to_ascii_lowercase(), port))
}

/// What one round of asking learned, for the error when no primary is
/// found: the last answer of each sentinel.
struct Notes {
    answers: Vec<Option<String>>,
}

impl Notes {
    fn set(&mut self, i: usize, note: String) {
        self.answers[i] = Some(note);
    }

    /// Sentinel `i` named `server`, which is asked now: that is what is said
    /// if the time is up before it answers, unless an earlier round heard
    /// from the same server why it will not do.
    fn asking(&mut self, i: usize, server: &str) {
        let named = format!("named {server} as the primary, ");
        let known = format!("{named}but: ");
        if !matches!(&self.answers[i], Some(note) if note.starts_with(&known)) {
            self.answers[i] = Some(named + "which has not answered yet");
        }
    }

    fn summary(&self, addrs: &[(String, u16)]) -> String {
        let mut out = String::new();
        for ((host, port), answer) in addrs.iter().zip(&self.answers) {
            if !out.is_empty() {
                out.push_str("; ");
            }
            let host = if host.contains(':') {
                format!("[{host}]")
            } else {
                host.clone()
            };
            let answer = answer.as_deref().unwrap_or("not asked yet");
            out.push_str(&format!("{host}:{port}: {answer}"));
        }
        out
    }
}

/// Connects to the primary that the sentinels name, within the connect
/// timeout.
pub(crate) async fn connect(config: &Config, sentinels: &Sentinels) -> Result<Startup, Error> {
    let addrs = sentinels
        .addrs
        .iter()
        .map(|a| parse_addr(a))
        .collect::<Result<Vec<_>, _>>()?;
    if addrs.is_empty() {
        return Err(Error::config(
            "Config::sentinels was given no sentinel: list at least one host:port (three or more \
             in production, so that a quorum survives losing one)",
        ));
    }
    if sentinels.master.is_empty() {
        return Err(Error::config(
            "Config::sentinels was given an empty master name: give the name the sentinels \
             monitor (`sentinel monitor <name> ...` in sentinel.conf)",
        ));
    }
    let notes = RefCell::new(Notes {
        answers: vec![None; addrs.len()],
    });
    let search = search(config, sentinels, &addrs, &notes);
    if let Ok(result) = giong::time::timeout(config.connect_timeout, search).await {
        return result;
    }
    let notes = notes.into_inner();
    let summary = notes.summary(&addrs);
    Err(Error::new(
        ErrorKind::Connect,
        format!(
            "cannot connect to {}: no primary found within the connect timeout of {:?} (raise it \
             with Config::connect_timeout, or check the sentinels and the master name). The \
             sentinels answered: {summary}",
            sentinels.describe(),
            config.connect_timeout,
        ),
    ))
}

/// Where capability grants let a round not go.
#[derive(Default)]
struct Denied {
    /// How many sentinels, and the last of these refusals.
    sentinels: usize,
    sentinel: Option<Error>,
    /// The server that a sentinel named as the primary.
    primary: Option<Error>,
    /// Something else was in the way too, and may be over soon: a sentinel did
    /// not answer, which may name another primary than one that is behind, or a
    /// server that was named could not be reached.
    more: bool,
}

impl Denied {
    /// The refusal that asking all `n` sentinels again will not change.
    fn last(self, n: usize) -> Option<Error> {
        let sentinel = self.sentinel.filter(|_| self.sentinels == n);
        self.primary.filter(|_| !self.more).or(sentinel)
    }
}

async fn search(
    config: &Config,
    sentinels: &Sentinels,
    addrs: &[(String, u16)],
    notes: &RefCell<Notes>,
) -> Result<Startup, Error> {
    let n = addrs.len();
    let share = (config.connect_timeout / n as u32).max(LEAST_SHARE);
    let mut pause = FIRST_PAUSE;
    loop {
        let first = sentinels.last.load(Ordering::Relaxed) % n;
        let mut unknown = 0;
        let mut refused = 0;
        let mut denied = Denied::default();
        let mut tried: Vec<(String, u16)> = Vec::new();
        for k in 0..n {
            let i = (first + k) % n;
            let (host, port) = &addrs[i];
            let at = config.for_sentinel(host, *port);
            let named = match giong::time::timeout(share, ask(&at, &sentinels.master)).await {
                Err(_) => {
                    notes
                        .borrow_mut()
                        .set(i, format!("no answer within {share:?}"));
                    denied.more = true;
                    continue;
                }
                Ok(Err(e)) if e.kind() == ErrorKind::Config => return Err(e),
                Ok(Err(e)) => {
                    if e.kind() == ErrorKind::Auth {
                        refused += 1;
                    }
                    notes.borrow_mut().set(i, e.to_string());
                    if giong::grant::is_refusal(&e) {
                        denied.sentinels += 1;
                        denied.sentinel = Some(e);
                    } else if e.kind() != ErrorKind::Auth {
                        denied.more = true;
                    }
                    continue;
                }
                Ok(Ok(None)) => {
                    unknown += 1;
                    notes.borrow_mut().set(
                        i,
                        format!("does not monitor a master named {:?}", sentinels.master),
                    );
                    continue;
                }
                Ok(Ok(Some(named))) => named,
            };
            let primary = config.for_primary(&named.0, named.1);
            let where_ = primary.target();
            if tried.contains(&named) {
                let note = format!("named {where_} as the primary too");
                notes.borrow_mut().set(i, note);
                continue;
            }
            tried.push(named);
            notes.borrow_mut().asking(i, &where_);
            match open_primary(&primary).await {
                Ok(mut startup) => {
                    // Not over what a watch has set meanwhile: this search
                    // may have begun before a failover.
                    let relaxed = Ordering::Relaxed;
                    let _ = sentinels.last.compare_exchange(first, i, relaxed, relaxed);
                    startup.at = Some(primary);
                    return Ok(startup);
                }
                Err(e) => {
                    let refused = giong::grant::is_refusal(&e);
                    // Wrong credentials or settings: asking again will not help.
                    if !refused && matches!(e.kind(), ErrorKind::Auth | ErrorKind::Config) {
                        return Err(e);
                    }
                    let note = format!("named {where_} as the primary, but: {e}");
                    notes.borrow_mut().set(i, note);
                    match refused {
                        true => denied.primary = Some(e),
                        false => denied.more = true,
                    }
                }
            }
        }
        if unknown == n {
            return Err(Error::new(
                ErrorKind::Connect,
                format!(
                    "cannot connect to {}: no sentinel monitors a master by that name; check it \
                     against `sentinel monitor <name> ...` in sentinel.conf (or SENTINEL MASTERS)",
                    sentinels.describe()
                ),
            ));
        }
        if refused == n {
            return Err(Error::new(
                ErrorKind::Auth,
                format!(
                    "cannot connect to {}: every sentinel refused to answer without the right \
                     password; set Config::sentinel_password (?sentinel-password= in the URL) \
                     to the sentinels' `requirepass`. The sentinels answered: {}",
                    sentinels.describe(),
                    notes.borrow().summary(addrs)
                ),
            ));
        }
        if let Some(e) = denied.last(n) {
            return Err(e);
        }
        // A failover under way, or sentinels out of reach: ask again soon.
        giong::time::sleep(pause).await;
        pause = (pause * 2).min(MAX_PAUSE);
    }
}

/// Asks one sentinel where the primary named `master` is: `None` when it
/// does not monitor one by that name.
async fn ask(at: &Config, master: &str) -> Result<Option<(String, u16)>, Error> {
    let [answer] = answers(at, [address_of(master)]).await?;
    address(at, answer)
}

/// The same, with the epoch of the sentinel's configuration: each failover
/// gives the master a new one with a higher epoch, so of two sentinels that
/// name different primaries the one with the higher epoch is right. `None`
/// for the epoch when the sentinel does not tell it (its ACL may forbid
/// `SENTINEL MASTER`), and `None` for all of it when there is no answer
/// within the connect timeout.
async fn ask_with_epoch(at: &Config, master: &str) -> Result<Option<Named>, Error> {
    // In this order: were there a failover between the two, the new address
    // would come with the old epoch, and not the old one with the new epoch.
    let state = cmd("SENTINEL").arg("MASTER").arg(master);
    let asked = answers(at, [state, address_of(master)]);
    let Ok(answered) = giong::time::timeout(at.connect_timeout, asked).await else {
        return Ok(None);
    };
    let [state, answer] = answered?;
    let epoch = match state {
        Value::Map(fields) => fields
            .iter()
            .find(|(k, _)| k.as_str() == Some("config-epoch"))
            .and_then(|(_, v)| v.as_str()?.parse().ok()),
        _ => None,
    };
    Ok(address(at, answer)?.map(|primary| Named { primary, epoch }))
}

/// What a sentinel says of the master.
struct Named {
    primary: (String, u16),
    epoch: Option<u64>,
}

impl Named {
    /// Whether that sentinel has not heard of the configuration of `epoch`.
    /// One that does not tell its own cannot be seen to be behind.
    fn is_behind(&self, epoch: u64) -> bool {
        self.epoch.is_some_and(|told| told < epoch)
    }
}

fn address_of(master: &str) -> Cmd {
    cmd("SENTINEL").arg("GET-MASTER-ADDR-BY-NAME").arg(master)
}

/// Logs in to a sentinel and has it answer the questions, on a connection of
/// their own.
async fn answers<const N: usize>(at: &Config, questions: [Cmd; N]) -> Result<[Value; N], Error> {
    let stream = connect::open_stream(at).await?;
    // HELLO (with the sentinel's password) and the questions, written one
    // after the other and answered in one round trip.
    let hello = connect::hello(at, at.password.as_deref())?;
    let (written, mut hello) = stream.write_all(hello).await;
    hello.wipe();
    written.map_err(|e| connect_error(at, "writing to the sentinel failed", e))?;
    let mut out = Vec::new();
    for question in &questions {
        question.encode(&mut out);
    }
    let (written, _) = stream.write_all(out).await;
    written.map_err(|e| connect_error(at, "writing to the sentinel failed", e))?;

    let mut buf = crate::resp::ReadBuf::new();
    let target = at.target();
    match connect::read(at, &stream, &mut buf).await? {
        Value::Map(fields) => {
            let server = connect::server_info(fields);
            if server.mode != "sentinel" {
                return Err(Error::new(
                    ErrorKind::Connect,
                    format!(
                        "{target} is not a sentinel (its HELLO says mode {:?}): \
                         Config::sentinels takes the sentinels' addresses (port {SENTINEL_PORT} \
                         by default), not the servers'",
                        server.mode
                    ),
                ));
            }
        }
        Value::Error(e) => {
            let refused = connect::hello_error(at, e);
            return Err(if refused.kind() == ErrorKind::Auth {
                Error::new(
                    ErrorKind::Auth,
                    format!(
                        "the sentinel at {target} refused to log in: {refused} (the sentinels' \
                         password is Config::sentinel_password, ?sentinel-password= in the URL)"
                    ),
                )
            } else {
                refused
            });
        }
        other => {
            return Err(Error::protocol(format!(
                "the sentinel at {target} answered HELLO with {}",
                other.describe()
            )))
        }
    }
    let mut answers = [const { Value::Nil }; N];
    for answer in &mut answers {
        *answer = connect::read(at, &stream, &mut buf).await?;
    }
    Ok(answers)
}

/// The address in a sentinel's answer to `SENTINEL GET-MASTER-ADDR-BY-NAME`.
fn address(at: &Config, answer: Value) -> Result<Option<(String, u16)>, Error> {
    let target = at.target();
    match answer {
        Value::Nil => Ok(None),
        Value::Array(parts) if parts.len() == 2 => {
            let host = parts[0].as_str().filter(|h| !h.is_empty());
            let port = parts[1]
                .as_str()
                .and_then(|p| p.parse::<u16>().ok())
                .or_else(|| parts[1].as_int().and_then(|p| u16::try_from(p).ok()))
                .filter(|&p| p != 0);
            match (host, port) {
                (Some(host), Some(port)) => Ok(Some((host.to_ascii_lowercase(), port))),
                _ => Err(Error::protocol(format!(
                    "the sentinel at {target} named the primary with an address that is not a \
                     host and a port: {}",
                    Value::Array(parts).describe()
                ))),
            }
        }
        Value::Error(e) => Err(Error::with_server(
            ErrorKind::Connect,
            format!("the sentinel at {target} refused SENTINEL GET-MASTER-ADDR-BY-NAME"),
            e,
        )),
        other => Err(Error::protocol(format!(
            "the sentinel at {target} answered SENTINEL GET-MASTER-ADDR-BY-NAME with {}",
            other.describe()
        ))),
    }
}

/// Opens the connection to the server a sentinel named, and checks with
/// `ROLE` that it is a primary: during a failover a sentinel may still
/// name the old one, now a replica.
async fn open_primary(primary: &Config) -> Result<Startup, Error> {
    let mut startup = connect::open(primary).await?;
    let target = primary.target();
    if startup.server.mode == "sentinel" {
        return Err(Error::new(
            ErrorKind::Connect,
            format!("{target} is a sentinel, not a Redis server"),
        ));
    }
    let mut role = Vec::new();
    cmd("ROLE").encode(&mut role);
    let (written, _) = startup.stream.write_all(role).await;
    written.map_err(|e| connect_error(primary, "writing to the server failed", e))?;
    match connect::read(primary, &startup.stream, &mut startup.buf).await? {
        Value::Array(parts) => match parts.first().and_then(Value::as_str) {
            Some("master") => Ok(startup),
            Some(role) => Err(Error::new(
                ErrorKind::Connect,
                format!("it is a {role}, not the primary (a failover is under way)"),
            )),
            None => Err(Error::protocol(format!(
                "{target} answered ROLE without a role"
            ))),
        },
        Value::Error(e) => Err(Error::with_server(
            ErrorKind::Connect,
            format!(
                "{target} refused ROLE, which giong-redis sends to check that the server the \
                 sentinels named is the primary (allow it to the user: +role)"
            ),
            e,
        )),
        other => Err(Error::protocol(format!(
            "{target} answered ROLE with {}",
            other.describe()
        ))),
    }
}

/// Runs `fut` until it ends (`Some`) or `alive` says to stop (`None`);
/// `alive` keeps the waker, to wake the task when that changes.
async fn until_stopped<F: Future>(
    alive: &mut impl FnMut(&Waker) -> bool,
    fut: F,
) -> Option<F::Output> {
    let mut fut = pin!(fut);
    poll_fn(|cx| {
        if !alive(cx.waker()) {
            return Poll::Ready(None);
        }
        fut.as_mut().poll(cx).map(Some)
    })
    .await
}

/// Where a `+switch-master` event says that the primary named `master` is
/// now; `None` when it is about another one. The event reads `<master> <old
/// ip> <old port> <new ip> <new port>`, and only the name can have spaces.
fn switched(event: &[u8], master: &str) -> Option<(String, u16)> {
    let mut words = std::str::from_utf8(event).ok()?.rsplitn(5, ' ');
    let port = words.next()?.parse().ok()?;
    let host = words.next()?.to_ascii_lowercase();
    (words.nth(2)? == master).then_some((host, port))
}

/// Watches the sentinels for failovers of the master, subscribed to
/// `+switch-master` on every one of them, and calls `primary_is` with where
/// the primary is, until `alive` says to stop: on each failover, and once a
/// subscription stands, with what that sentinel then answers. The failover may
/// have been before it: after the connection that started the watch was
/// opened, or while a sentinel could not be reached. A pool runs it, so that
/// it leaves its connections to the old primary at once rather than when the
/// sentinels reconfigure it (seconds later, and only if it is still up).
///
/// Every one, because one alone can be silent about a failover that the others
/// announce: cut off from them, frozen, or in Redis' TILT mode, in which a
/// sentinel does nothing for 30 s after its clock jumped or it was held up,
/// by a slow disk for one. Its connection stays open meanwhile.
///
/// While no sentinel can be reached a failover is not seen here; the
/// connections to the old primary are then left when one can again, or when
/// they close or answer `READONLY`.
pub(crate) async fn watch(
    config: Config,
    mut alive: impl FnMut(&Waker) -> bool,
    primary_is: impl FnMut((String, u16)),
) {
    let Some(sentinels) = config.sentinel.clone() else {
        return;
    };
    let all: Vec<Config> = sentinels
        .addrs
        .iter()
        .filter_map(|a| parse_addr(a).ok())
        .map(|(host, port)| config.for_sentinel(&host, port))
        .collect();
    if all.is_empty() {
        return;
    }
    let first = sentinels.last.load(Ordering::Relaxed) % all.len();
    let known = Known {
        epoch: Cell::new(0),
        told: all.iter().map(|_| Cell::new(None)).collect(),
        begun: Cell::new(false),
        unsure: Cell::new(false),
        changed: Cell::new(false),
        primary_is: RefCell::new(primary_is),
        sentinels: &sentinels,
    };
    let mut follows: Vec<_> = all
        .iter()
        .enumerate()
        .map(|(i, at)| Box::pin(known.follow_for_good(i, at, i == first)))
        .collect();
    let follows = poll_fn(|cx| loop {
        // What one of them learns may be what another waits for.
        known.changed.set(false);
        for f in &mut follows {
            let _: Poll<()> = f.as_mut().poll(cx);
        }
        if !known.changed.get() {
            return Poll::<()>::Pending;
        }
    });
    until_stopped(&mut alive, follows).await;
}

/// What the sentinels have told the watch.
///
/// A sentinel that has been cut off, or has not heard of a failover yet, goes
/// on naming the old primary: it must not take the pool back there. So of two
/// that differ the one with the higher epoch is believed, and `epoch` stays
/// when the sentinel that told it goes away. But epochs start again from 0 in
/// sentinels that were set up anew, and a sentinel announces only what is
/// newer than what it knew: an event is news whatever its epoch, unless a
/// sentinel that is there knows better.
///
/// An event does not tell the epoch either, so the sentinel is asked for it.
/// Until it answers, the watch only knows a lower bound, which another one
/// that has not heard of the failover may be above: its answer waits.
struct Known<'a, F> {
    /// Of the newest configuration that a sentinel told of.
    epoch: Cell<u64>,
    /// For each sentinel the epoch it told last, `None` while the watch is not
    /// subscribed to it.
    told: Vec<Cell<Option<u64>>>,
    /// Whether the first sentinel has answered, or could not.
    begun: Cell<bool>,
    /// Whether a sentinel that announced a failover is being asked for its
    /// epoch.
    unsure: Cell<bool>,
    /// Whether any of this changed.
    changed: Cell<bool>,
    primary_is: RefCell<F>,
    sentinels: &'a Sentinels,
}

impl<F: FnMut((String, u16))> Known<'_, F> {
    /// Follows what the sentinel number `i` says, whenever it can be reached.
    /// Unless it is the `first`, it waits for what that one says to begin
    /// with: that is the sentinel that named the primary to the connection
    /// which started the watch.
    async fn follow_for_good(&self, i: usize, at: &Config, first: bool) {
        if !first {
            self.once(|| self.begun.get()).await;
        }
        let mut pause = FIRST_PAUSE;
        loop {
            let since = giong::time::Instant::now();
            // Why it ended is no matter: the sentinel is asked again, after a
            // pause that grows while it does not stay. One that cannot be
            // reached, or ends each subscription, is not asked in a loop.
            let _ = self.follow(i, at).await;
            self.told[i].set(None);
            self.begun.set(true);
            self.changed.set(true);
            if since.elapsed() >= WATCH_MAX_PAUSE {
                pause = FIRST_PAUSE;
            }
            giong::time::sleep(pause).await;
            pause = (pause * 2).min(WATCH_MAX_PAUSE);
        }
    }

    /// The same until its subscription ends or it does not know the primary.
    async fn follow(&self, i: usize, at: &Config) -> Result<(), Error> {
        let master = &self.sentinels.master;
        let mut sub = Box::pin(PubSub::connect(at)).await?;
        sub.subscribe("+switch-master").await?;
        sub.hears_little();
        // Only now, with the subscription confirmed: a failover that this
        // answer does not tell of is announced.
        let Some(named) = self.ask(at).await? else {
            return Ok(());
        };
        self.answered(i, named);
        self.begun.set(true);
        let mut events = pin!(async {
            loop {
                let event = sub.next_message().await?;
                if let Some(primary) = switched(event.payload(), master) {
                    self.announced(i, at, primary).await;
                }
            }
        });
        let mut catches_up = pin!(self.catches_up(i, at));
        poll_fn(|cx| {
            if let Poll::Ready(never) = catches_up.as_mut().poll(cx) {
                match never {}
            }
            events.as_mut().poll(cx)
        })
        .await
    }

    /// Asks the sentinel, in memory that is there only meanwhile: the watch
    /// is idle for days. The answer can be compared with `epoch`, which takes
    /// as long as the sentinels that announced a failover need to tell it, at
    /// most the connect timeout.
    async fn ask(&self, at: &Config) -> Result<Option<Named>, Error> {
        let named = self.ask_at_once(at).await;
        self.once(|| !self.unsure.get()).await;
        named
    }

    async fn ask_at_once(&self, at: &Config) -> Result<Option<Named>, Error> {
        Box::pin(ask_with_epoch(at, &self.sentinels.master)).await
    }

    /// What the sentinel answered to a question.
    fn answered(&self, i: usize, named: Named) {
        // Without its epoch an answer counts until there was a failover.
        let told = named.epoch.unwrap_or(0);
        self.told[i].set(Some(told));
        self.changed.set(true);
        // Of the same configuration as another one that is there: nothing new.
        // Nor is it if they differ, which they do only without their epochs.
        let as_new = told == self.epoch.get() && !self.is_known_by_another(i);
        if told > self.epoch.get() || as_new {
            self.epoch.set(told);
            self.believe(i, named.primary);
        }
    }

    /// A failover to `primary` that the sentinel announced.
    async fn announced(&self, i: usize, at: &Config, primary: (String, u16)) {
        // Behind another one, it catches up: as a rule with what that one told
        // before it. So it is asked first, until it answers: a guess at its
        // epoch could be too high, and hide the next failover.
        let mut pause = FIRST_PAUSE;
        while self.is_behind(i) && self.is_known_by_another(i) {
            match self.ask(at).await {
                Ok(Some(named)) if named.epoch.is_some() => return self.answered(i, named),
                // It does not tell its epoch, to this client.
                Ok(Some(_)) => break,
                _ => {}
            }
            giong::time::sleep(pause).await;
            pause = (pause * 2).min(WATCH_MAX_PAUSE);
        }
        // At once: the old primary still takes writes, which are lost. The
        // event does not tell the new epoch, only that it is higher.
        self.epoch.set(self.epoch.get() + 1);
        self.told[i].set(Some(self.epoch.get()));
        self.changed.set(true);
        self.believe(i, primary);
        // Not by `ask`: the others wait for this answer. So nothing else has
        // been learnt when it comes, and all of it counts: the primary may
        // have changed again since the event.
        self.unsure.set(true);
        let answer = self.ask_at_once(at).await;
        self.unsure.set(false);
        self.changed.set(true);
        if let Ok(Some(named)) = answer {
            if let Some(epoch) = named.epoch {
                self.epoch.set(epoch);
                self.told[i].set(Some(epoch));
            }
            self.believe(i, named.primary);
        }
    }

    /// Asks the sentinel again while it is behind and none that is not can be
    /// reached. When it has caught up it announces nothing if the primary is
    /// again the one that it named all along.
    async fn catches_up(&self, i: usize, at: &Config) -> std::convert::Infallible {
        loop {
            let left_alone = || self.is_behind(i) && !self.is_known_by_another(i);
            self.once(left_alone).await;
            let mut pause = FIRST_PAUSE;
            while left_alone() {
                giong::time::sleep(pause).await;
                pause = (pause * 2).min(WATCH_MAX_PAUSE);
                if let Ok(Some(named)) = self.ask(at).await {
                    if !named.is_behind(self.epoch.get()) {
                        self.answered(i, named);
                    }
                }
            }
        }
    }

    fn believe(&self, i: usize, primary: (String, u16)) {
        // New connections ask this sentinel first: another one may be behind,
        // and would lead them back to the old primary.
        self.sentinels.last.store(i, Ordering::Relaxed);
        (self.primary_is.borrow_mut())(primary);
    }

    /// Whether the sentinel, which is there, has not heard of the newest
    /// configuration.
    fn is_behind(&self, i: usize) -> bool {
        self.told[i].get().is_some_and(|e| e < self.epoch.get())
    }

    /// Whether another sentinel that is there has.
    fn is_known_by_another(&self, i: usize) -> bool {
        let newest = |t: &Cell<Option<u64>>| t.get().is_some_and(|e| e >= self.epoch.get());
        (self.told.iter().enumerate()).any(|(j, t)| j != i && newest(t))
    }

    /// Waits until `holds`, which is looked at whenever something changed.
    async fn once(&self, holds: impl Fn() -> bool) {
        poll_fn(|_| match holds() {
            true => Poll::Ready(()),
            false => Poll::Pending,
        })
        .await;
    }
}

/// Fuzz and test entry: a sentinel address, read or refused, never a panic.
#[cfg(any(test, fuzzing))]
pub(crate) fn check_addr(addr: &str) {
    if let Ok((host, port)) = parse_addr(addr) {
        assert!(!host.is_empty() && port != 0, "{addr:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_read_strictly() {
        for (addr, host, port) in [
            ("10.0.0.1:26380", "10.0.0.1", 26380),
            ("Sentinel.Internal", "sentinel.internal", 26379),
            ("[::1]:5000", "::1", 5000),
            ("[fe80::1]", "fe80::1", 26379),
            ("::1", "::1", 26379),
            (" s1:1 ", "s1", 1),
        ] {
            assert_eq!(parse_addr(addr).unwrap(), (host.to_owned(), port), "{addr}");
        }
        for bad in [
            "", ":26379", "h:0", "h:65536", "h:x", "[::1", "[::1]x", "a b:1", "u@h:1", "h/x",
        ] {
            let e = parse_addr(bad).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Config, "{bad:?}");
        }
    }

    /// Out of time in the middle of a round, the error keeps the reason that
    /// the server gave in the round before.
    #[test]
    fn a_reason_that_is_known_is_kept_while_the_server_is_asked_again() {
        let addrs = [("s".to_owned(), 26379)];
        let mut notes = Notes {
            answers: vec![None],
        };
        notes.asking(0, "a:1");
        let waits = "s:26379: named a:1 as the primary, which has not answered yet";
        assert_eq!(notes.summary(&addrs), waits);
        notes.set(0, "named a:1 as the primary, but: it is a slave".to_owned());
        notes.asking(0, "a:1");
        let known = "s:26379: named a:1 as the primary, but: it is a slave";
        assert_eq!(notes.summary(&addrs), known);
        // Of another server nothing is known.
        notes.asking(0, "a:10");
        assert_eq!(notes.summary(&addrs), waits.replace("a:1", "a:10"));
    }

    #[test]
    fn a_switch_is_read_with_the_masters_whole_name() {
        let named = |event: &str| switched(event.as_bytes(), "my master");
        assert_eq!(
            named("my master 10.0.0.1 6379 Redis-2 6380"),
            Some(("redis-2".to_owned(), 6380))
        );
        assert_eq!(
            named("my master 10.0.0.1 6379 ::1 6380"),
            Some(("::1".to_owned(), 6380))
        );
        for other in [
            "my 10.0.0.1 6379 10.0.0.2 6379",
            "not my master 10.0.0.1 6379 10.0.0.2 6379",
            "my master 10.0.0.1 6379 10.0.0.2 port",
            "my master",
            "",
        ] {
            assert_eq!(named(other), None, "{other:?}");
        }
    }

    #[test]
    fn urls_name_the_sentinels_and_the_master() {
        let c = Config::from_url(
            "redis+sentinel://:pw@S1:26380,s2,[::1]:7000/my%20master/3?sentinel-password=sp\
             &tls=disable",
        )
        .unwrap();
        let s = c.sentinel.as_ref().unwrap();
        assert_eq!(s.master, "my master");
        assert_eq!(&*s.addrs, ["s1:26380", "s2:26379", "[::1]:7000"]);
        assert_eq!(c.database, 3);
        assert_eq!(c.password.as_deref(), Some("pw"));
        assert_eq!(c.sentinel_password.as_deref(), Some("sp"));
        assert!(!format!("{c:?}").contains("sp\""));
        assert_eq!(
            c.target(),
            "master \"my master\" (sentinels s1:26380, s2:26379, [::1]:7000)"
        );
        // Each sentinel is reached with its own password and no database;
        // the primary with the primary's.
        let at = c.for_sentinel("s1", 26380);
        assert_eq!(at.password.as_deref(), Some("sp"));
        assert_eq!((at.database, at.user.as_deref()), (0, None));
        assert!(at.sentinel.is_none());
        let p = c.for_primary("10.0.0.9", 6379);
        assert_eq!((p.password.as_deref(), p.database), (Some("pw"), 3));
        assert!(p.sentinel.is_none() && p.sentinel_password.is_none());

        let c = Config::from_url("redis+sentinel://localhost/mymaster").unwrap();
        assert_eq!(&*c.sentinel.as_ref().unwrap().addrs, ["localhost:26379"]);
        assert_eq!(c.database, 0);

        for bad in [
            "redis+sentinel://s1:26379",
            "redis+sentinel://s1:26379/",
            "redis+sentinel://s1,,s2/m",
            "redis+sentinel://s1:0/m",
            "redis+sentinel://s1/m/x",
            "redis+sentinel://s1/m?cacert=/x.pem",
            "redis://h?sentinel-password=x",
            "rediss+sentinel://s1/m?tls=disable",
        ] {
            let e = Config::from_url(bad).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Config, "{bad}");
        }
    }

    #[test]
    fn a_sentinel_password_is_not_sent_in_clear_text_to_another_machine() {
        let c = Config::new()
            .sentinels("m", &["10.0.0.1"])
            .sentinel_password("sp");
        let e = c.for_sentinel("10.0.0.1", 26379).plain().unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Config);
        let c = c.tls(crate::Tls::Disable);
        assert!(c.for_sentinel("10.0.0.1", 26379).plain().unwrap());
        // Without one, nothing secret goes to the sentinels.
        let c = Config::new().password("pw").sentinels("m", &["10.0.0.1"]);
        assert!(c.for_sentinel("10.0.0.1", 26379).plain().unwrap());
    }
}
