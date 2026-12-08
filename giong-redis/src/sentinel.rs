//! Finding the primary through Redis Sentinel: before each connection, the
//! sentinels are asked where the primary is, and the server found there is
//! checked to be one.

use std::cell::RefCell;
use std::fmt;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Poll, Waker};
use std::time::Duration;

use crate::cmd::cmd;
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
/// failovers while none answers.
const WATCH_MAX_PAUSE: Duration = Duration::from_secs(5);

/// The sentinels to ask, and the master they watch.
pub(crate) struct Sentinels {
    master: String,
    addrs: Box<[String]>,
    /// The sentinel that named the primary last time, asked first next time:
    /// shared by every clone of the configuration.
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
    match giong::time::timeout(
        config.connect_timeout,
        search(config, sentinels, &addrs, &notes),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(Error::new(
            ErrorKind::Connect,
            format!(
                "cannot connect to {}: no primary found within the connect timeout of {:?} \
                 (raise it with Config::connect_timeout, or check the sentinels and the master \
                 name). The sentinels answered: {}",
                sentinels.describe(),
                config.connect_timeout,
                notes.borrow().summary(&addrs)
            ),
        )),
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
                    continue;
                }
                Ok(Err(e)) if e.kind() == ErrorKind::Config => return Err(e),
                Ok(Err(e)) => {
                    if e.kind() == ErrorKind::Auth {
                        refused += 1;
                    }
                    notes.borrow_mut().set(i, e.to_string());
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
            if tried.contains(&named) {
                continue;
            }
            let primary = config.for_primary(&named.0, named.1);
            let where_ = primary.target();
            tried.push(named);
            match open_primary(&primary).await {
                Ok(mut startup) => {
                    sentinels.last.store(i, Ordering::Relaxed);
                    startup.at = Some(primary);
                    return Ok(startup);
                }
                // Wrong credentials or settings: asking again will not help.
                Err(e) if matches!(e.kind(), ErrorKind::Auth | ErrorKind::Config) => return Err(e),
                Err(e) => notes
                    .borrow_mut()
                    .set(i, format!("named {where_} as the primary, but: {e}")),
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
        // A failover under way, or sentinels out of reach: ask again soon.
        giong::time::sleep(pause).await;
        pause = (pause * 2).min(MAX_PAUSE);
    }
}

/// Asks one sentinel where the primary named `master` is: `None` when it
/// does not monitor one by that name.
async fn ask(at: &Config, master: &str) -> Result<Option<(String, u16)>, Error> {
    let stream = connect::open_stream(at).await?;
    // HELLO (with the sentinel's password) and the question, written one
    // after the other and answered in one round trip.
    let hello = connect::hello(at, at.password.as_deref())?;
    let (written, mut hello) = stream.write_all(hello).await;
    hello.wipe();
    written.map_err(|e| connect_error(at, "writing to the sentinel failed", e))?;
    let mut question = Vec::new();
    cmd("SENTINEL")
        .arg("GET-MASTER-ADDR-BY-NAME")
        .arg(master)
        .encode(&mut question);
    let (written, _) = stream.write_all(question).await;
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
    match connect::read(at, &stream, &mut buf).await? {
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

/// Watches the sentinels for failovers of the master, subscribed to
/// `+switch-master` on one of them at a time, and calls `failed_over` on
/// each, until `alive` says to stop. A pool runs it, so that it leaves its
/// connections to the old primary at once rather than when the sentinels
/// reconfigure it (seconds later, and only if it is still up).
///
/// A failover while no sentinel can be reached is not seen here; the
/// connections to the old primary are then left when they close or answer
/// `READONLY`.
pub(crate) async fn watch(
    config: Config,
    mut alive: impl FnMut(&Waker) -> bool,
    mut failed_over: impl FnMut(),
) {
    let Some(sentinels) = config.sentinel.clone() else {
        return;
    };
    let addrs: Vec<_> = sentinels
        .addrs
        .iter()
        .filter_map(|a| parse_addr(a).ok())
        .collect();
    if addrs.is_empty() {
        return;
    }
    let mut next = sentinels.last.load(Ordering::Relaxed);
    let mut pause = FIRST_PAUSE;
    loop {
        let (host, port) = &addrs[next % addrs.len()];
        next = next.wrapping_add(1);
        let at = config.for_sentinel(host, *port);
        let subscribed = until_stopped(&mut alive, async {
            let mut sub = PubSub::connect(&at).await?;
            sub.subscribe("+switch-master").await?;
            Ok::<_, Error>(sub)
        })
        .await;
        let mut sub = match subscribed {
            None => return,
            Some(Ok(sub)) => sub,
            Some(Err(_)) => {
                // The next sentinel, after a pause that grows while none
                // answers.
                if until_stopped(&mut alive, giong::time::sleep(pause))
                    .await
                    .is_none()
                {
                    return;
                }
                pause = (pause * 2).min(WATCH_MAX_PAUSE);
                continue;
            }
        };
        pause = FIRST_PAUSE;
        loop {
            match until_stopped(&mut alive, sub.next_message()).await {
                None => return,
                // `<master> <old ip> <old port> <new ip> <new port>`
                Some(Ok(event)) => {
                    let name = event.payload().split(|&b| b == b' ').next();
                    if name == Some(sentinels.master.as_bytes()) {
                        failed_over();
                    }
                }
                Some(Err(_)) => break,
            }
        }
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
        let e = c
            .for_sentinel("10.0.0.1", 26379)
            .tls_connector()
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Config);
        let c = c.tls(crate::Tls::Disable);
        assert!(c
            .for_sentinel("10.0.0.1", 26379)
            .tls_connector()
            .unwrap()
            .is_none());
        // Without one, nothing secret goes to the sentinels.
        let c = Config::new().password("pw").sentinels("m", &["10.0.0.1"]);
        assert!(c
            .for_sentinel("10.0.0.1", 26379)
            .tls_connector()
            .unwrap()
            .is_none());
    }
}
