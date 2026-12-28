//! `LISTEN`/`NOTIFY`: a connection of its own that receives the
//! notifications sent to some channels (the `listen` feature).

use std::collections::VecDeque;
use std::future::poll_fn;
use std::task::Waker;
use std::time::Duration;

use giong::companion::MadeUnder;

use crate::client::{Client, Next};
use crate::config::Config;
use crate::error::{Error, ErrorKind};

/// The longest channel name: PostgreSQL cuts identifiers at 63 bytes
/// (`NAMEDATALEN` - 1), and the notifications would then name another
/// channel.
const MAX_CHANNEL: usize = 63;

/// A notification sent with `NOTIFY` or `pg_notify` to a channel a
/// [`Listener`] listens to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    channel: String,
    payload: String,
    process_id: i32,
}

impl Notification {
    /// The channel it was sent to, as given to [`Pool::listen`](crate::Pool::listen).
    pub fn channel(&self) -> &str {
        &self.channel
    }

    /// What the sender attached, empty if nothing (at most 8000 bytes with
    /// PostgreSQL's default settings).
    pub fn payload(&self) -> &str {
        &self.payload
    }

    /// The process ID of the server session that sent it (`pg_backend_pid()`
    /// on that connection).
    pub fn process_id(&self) -> i32 {
        self.process_id
    }
}

/// The notifications a listener's connection received and nobody took yet.
pub(crate) struct Inbox {
    queue: VecDeque<Notification>,
    /// The bytes the notifications in `queue` hold.
    bytes: usize,
    limit: usize,
    /// Notifications were thrown away since the last one was taken.
    missed: bool,
    /// The listener waiting in `recv`.
    pub(crate) waker: Option<Waker>,
}

impl Inbox {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            queue: VecDeque::new(),
            bytes: 0,
            limit,
            missed: false,
            waker: None,
        }
    }

    /// Keeps a notification, unless the ones waiting would then hold more
    /// than the limit: they are all thrown away instead, and the listener
    /// is told that it missed some.
    pub(crate) fn push(&mut self, process_id: i32, channel: &str, payload: &str) {
        let size = std::mem::size_of::<Notification>() + channel.len() + payload.len();
        if self.bytes + size > self.limit {
            self.lose();
            return;
        }
        self.bytes += size;
        self.queue.push_back(Notification {
            channel: channel.to_owned(),
            payload: payload.to_owned(),
            process_id,
        });
        self.wake();
    }

    /// Throws away the notifications waiting, and marks some as missed.
    pub(crate) fn lose(&mut self) {
        self.queue = VecDeque::new();
        self.bytes = 0;
        self.missed = true;
        self.wake();
    }

    /// What `recv` returns next: that notifications were missed, then the
    /// ones that came after.
    pub(crate) fn take(&mut self) -> Option<Next> {
        if std::mem::take(&mut self.missed) {
            return Some(Next::Missed);
        }
        let n = self.queue.pop_front()?;
        self.bytes -= std::mem::size_of::<Notification>() + n.channel.len() + n.payload.len();
        Some(Next::Notification(n))
    }

    fn wake(&mut self) {
        if let Some(w) = self.waker.take() {
            crate::wake(w);
        }
    }
}

/// A connection of its own that receives the notifications sent with
/// `NOTIFY` (or `pg_notify`) to the channels it listens to. Made by
/// [`Pool::listen`](crate::Pool::listen); built with the `listen` feature.
///
/// ```no_run
/// # async fn f(pool: &giong_postgres::Pool) -> Result<(), giong_postgres::Error> {
/// use giong_postgres::ErrorKind;
///
/// let mut listener = pool.listen("jobs").await?;
/// // Listening from here on: what was queued before is read now, and
/// // nothing sent from here on is missed.
/// run_queued_jobs(pool).await?;
/// loop {
///     match listener.recv().await {
///         Ok(n) => println!("{}: {}", n.channel(), n.payload()),
///         // The connection was opened again (or too many notifications
///         // waited): some may be lost, so look again at what they report.
///         Err(e) if e.kind() == ErrorKind::NotificationsMissed => run_queued_jobs(pool).await?,
///         // Opening it again failed; recv tries again, after a pause.
///         Err(e) if e.is_transient() => eprintln!("{e}"),
///         Err(e) => return Err(e),
///     }
/// }
/// # }
/// # async fn run_queued_jobs(_: &giong_postgres::Pool) -> Result<(), giong_postgres::Error> { Ok(()) }
/// ```
///
/// The connection is not one of the pool's: it does not count towards the
/// pool's `max_size`, nor is it closed when idle or old. It counts towards
/// the server's `max_connections`. Dropping the listener closes it, which
/// ends its `LISTEN`s.
///
/// # Delivery
///
/// PostgreSQL sends a notification to every session listening
/// to its channel when the transaction that sent it commits (at once outside
/// a transaction), in commit order, with duplicates within one transaction
/// sent once. A notification sent while the listener's connection is closed
/// is not sent to it later, so a notification is a hint that something
/// changed, not the change itself: keep the state in tables, and read it
/// again when [`recv`](Self::recv) reports
/// [`ErrorKind::NotificationsMissed`].
///
/// # Reconnecting
///
/// When the connection closes (the server restarted, the
/// network failed, an administrator ended the session), `recv` first returns
/// the notifications already received, then opens a new connection with the
/// same configuration, listens to the same channels on it, and returns an
/// [`ErrorKind::NotificationsMissed`] error that says why the old one
/// closed. It is returned after the new connection listens, so state read
/// once it is returned misses no change. If opening fails, `recv` returns
/// that error ([`ErrorKind::Connect`], which [`is_transient`](Error::is_transient),
/// or [`ErrorKind::Auth`] if the server now refuses the credentials), and
/// the next call tries again after a pause of 100 ms that doubles with each
/// failure in a row up to 5 s, less a random part of up to half, so that
/// many listeners do not try together.
///
/// An application that times its attempts itself, across listeners or
/// replicas, switches this off with
/// [`set_auto_reconnect(false)`](Self::set_auto_reconnect): once the
/// notifications already received are read, `recv` returns the error the
/// connection closed with, until it is switched on again.
///
/// # Memory
///
/// Notifications received wait in the listener until `recv`
/// takes them, up to
/// [`Config::max_result_size`](crate::Config::max_result_size) bytes (64 MiB
/// by default). One more than that throws away those waiting, and `recv`
/// returns [`ErrorKind::NotificationsMissed`] before the next ones.
///
/// A listener belongs to the worker that made it, like a
/// [`Client`](crate::Client).
pub struct Listener {
    config: Config,
    /// `None` once the connection closed, until `recv` opens a new one.
    client: Option<Client>,
    channels: Vec<Box<str>>,
    /// Why the last connection closed, until `recv` reports it.
    closed: Option<Error>,
    /// Attempts to open a connection that failed in a row.
    failures: u32,
    auto_reconnect: bool,
    /// The pool's, which connections are opened under (see `Pool`).
    grants: MadeUnder,
}

impl Listener {
    /// Opens a connection and listens to `channel` on it.
    pub(crate) async fn open(
        config: Config,
        grants: MadeUnder,
        channel: &str,
    ) -> Result<Listener, Error> {
        check_channel(channel)?;
        let channels: Vec<Box<str>> = vec![channel.into()];
        let client = grants.run(connect(&config, &channels)).await?;
        Ok(Listener {
            config,
            client: Some(client),
            channels,
            closed: None,
            failures: 0,
            auto_reconnect: true,
            grants,
        })
    }

    /// Controls whether [`recv`](Self::recv) opens a new connection after a
    /// disconnect. Enabled by default. Disable this to manage retries in the
    /// caller. A closed listener keeps returning the disconnect error until
    /// it is replaced or automatic reconnect is enabled again.
    pub fn set_auto_reconnect(&mut self, enabled: bool) {
        self.auto_reconnect = enabled;
    }

    /// The next notification sent to one of the channels listened to, in
    /// the order the server sent them; waits for one. Notifications for a
    /// channel [`unlisten`](Self::unlisten)ed are not returned, even those
    /// received before.
    ///
    /// Returns an [`ErrorKind::NotificationsMissed`] error when some may
    /// have been lost: after the connection closed and a new one was opened
    /// (see [Reconnecting](Self#reconnecting)), or when more notifications
    /// waited than the listener keeps (see [Memory](Self#memory)). Read the
    /// state the notifications report on again, then call `recv` again. Any
    /// other error comes from opening a new connection, and the next call
    /// tries again. If [automatic reconnect is disabled](Self::set_auto_reconnect),
    /// the disconnect error is returned instead of opening a new connection.
    ///
    /// Cancel safe: if the future is dropped, no notification is lost; the
    /// next call returns it. A connection being opened is closed, and the
    /// next call opens one again.
    pub async fn recv(&mut self) -> Result<Notification, Error> {
        while let Some(client) = &self.client {
            match poll_fn(|cx| client.poll_notification(cx)).await {
                Next::Notification(n) => {
                    if self.channels.iter().any(|c| **c == *n.channel) {
                        return Ok(n);
                    }
                }
                Next::Missed => {
                    return Err(Error::new(
                        ErrorKind::NotificationsMissed,
                        "notifications were thrown away: more of them waited than \
                         Config::max_result_size allows (or one was larger); some \
                         notifications are lost, so read the state they report on again, \
                         then call recv again. Call recv more often, or raise \
                         Config::max_result_size",
                    ));
                }
                Next::Closed(e) => {
                    self.client = None;
                    self.closed = Some(e);
                }
            }
        }
        if !self.auto_reconnect {
            return Err(self
                .closed
                .as_ref()
                .expect("closed listener has an error")
                .clone());
        }
        self.reopen().await
    }

    /// Opens a new connection after the last one closed: an
    /// [`ErrorKind::NotificationsMissed`] error once it listens, or the
    /// error opening it failed with.
    #[cold]
    async fn reopen(&mut self) -> Result<Notification, Error> {
        if self.failures > 0 {
            giong::time::sleep(backoff(self.failures)).await;
        }
        // Counted before trying: a call dropped while connecting still waits
        // before the next attempt.
        self.failures = self.failures.saturating_add(1);
        let connect = connect(&self.config, &self.channels);
        let client = self.grants.run(connect).await.map_err(|e| {
            e.context(
                "the listener's connection closed and opening a new one failed; the next \
                 recv tries again",
            )
        })?;
        self.client = Some(client);
        self.failures = 0;
        let why = match self.closed.take() {
            Some(e) => e.to_string(),
            None => "it was closed".to_owned(),
        };
        Err(Error::new(
            ErrorKind::NotificationsMissed,
            format!(
                "the listener's connection closed ({why}) and a new one now listens to the same \
                 {} channel(s); notifications sent in between are lost, so read the state they \
                 report on again, then call recv again",
                self.channels.len()
            ),
        ))
    }

    /// Listens to one more channel as well. Nothing is sent if it already
    /// listens to it.
    ///
    /// Fails with [`ErrorKind::Statement`] for a name that is empty, longer
    /// than 63 bytes or contains a NUL byte, with nothing sent; and with the
    /// server's error if it refuses (a standby does not take `LISTEN`).
    /// While the connection is closed, the channel is listened to on the
    /// next one, which [`recv`](Self::recv) opens and reports.
    ///
    /// Cancel safe: if the future is dropped, the channel is listened to all
    /// the same.
    pub async fn listen(&mut self, channel: &str) -> Result<(), Error> {
        check_channel(channel)?;
        if self.channels.iter().any(|c| **c == *channel) {
            return Ok(());
        }
        self.channels.push(channel.into());
        let Some(client) = &self.client else {
            return Ok(());
        };
        match client.batch_execute(&statement("LISTEN", channel)).await {
            Err(e) if e.kind() != ErrorKind::Closed => {
                self.channels.retain(|c| **c != *channel);
                Err(e)
            }
            // A closed connection: the next one listens to it.
            _ => Ok(()),
        }
    }

    /// Stops listening to a channel: from now on [`recv`](Self::recv)
    /// returns none of its notifications. Nothing is sent if it does not
    /// listen to it.
    ///
    /// Fails with [`ErrorKind::Statement`] for a name that could not have
    /// been listened to, and with the server's error if it refuses; the
    /// channel's notifications are not returned all the same.
    ///
    /// Cancel safe: if the future is dropped, the channel is unlistened all
    /// the same.
    pub async fn unlisten(&mut self, channel: &str) -> Result<(), Error> {
        check_channel(channel)?;
        let before = self.channels.len();
        self.channels.retain(|c| **c != *channel);
        if self.channels.len() == before {
            return Ok(());
        }
        let Some(client) = &self.client else {
            return Ok(());
        };
        match client.batch_execute(&statement("UNLISTEN", channel)).await {
            Err(e) if e.kind() != ErrorKind::Closed => Err(e),
            _ => Ok(()),
        }
    }

    /// The channels it listens to, in the order they were added.
    pub fn channels(&self) -> impl Iterator<Item = &str> {
        self.channels.iter().map(|c| &**c)
    }
}

impl std::fmt::Debug for Listener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listener")
            .field("server", &self.config.target())
            .field("channels", &self.channels)
            .field("connected", &self.client.is_some())
            .finish()
    }
}

/// Opens a connection that keeps its notifications, and listens to
/// `channels` on it.
async fn connect(config: &Config, channels: &[Box<str>]) -> Result<Client, Error> {
    let client = Client::connect(config).await?;
    client.keep_notifications(config.max_result_size);
    if !channels.is_empty() {
        let mut sql = String::new();
        for c in channels {
            sql.push_str(&statement("LISTEN", c));
            sql.push(';');
        }
        client.batch_execute(&sql).await?;
    }
    Ok(client)
}

/// `LISTEN "channel"` (or `UNLISTEN`): quoted, so the name is taken as it
/// is, as `pg_notify` takes it, not folded to lower case.
fn statement(verb: &str, channel: &str) -> String {
    let mut sql = String::with_capacity(verb.len() + channel.len() + 3);
    sql.push_str(verb);
    sql.push_str(" \"");
    for ch in channel.chars() {
        if ch == '"' {
            sql.push('"');
        }
        sql.push(ch);
    }
    sql.push('"');
    sql
}

fn check_channel(channel: &str) -> Result<(), Error> {
    let why = if channel.is_empty() {
        "is empty"
    } else if channel.len() > MAX_CHANNEL {
        "is longer than 63 bytes, where PostgreSQL cuts channel names"
    } else if channel.contains('\0') {
        "contains a NUL byte"
    } else {
        return Ok(());
    };
    Err(Error::new(
        ErrorKind::Statement,
        format!(
            "the channel name {channel:?} {why}, so LISTEN was not sent; use a name of 1 to 63 \
             bytes, without NUL, the same one NOTIFY or pg_notify sends to"
        ),
    ))
}

/// The pause before the next attempt after `failures` attempts to open a
/// listener's connection failed in a row: 100 ms doubling to 5 s, less a
/// random part of up to half, so that many listeners do not try together.
fn backoff(failures: u32) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let full = Duration::from_millis(100)
        .saturating_mul(1 << failures.saturating_sub(1).min(6))
        .min(Duration::from_secs(5));
    // Not for secrets: only spreads the attempts. The standard library
    // seeds each RandomState differently.
    let seed = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    full - (full / 2).mul_f64((seed % 1024) as f64 / 1024.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_names_are_quoted_as_they_are() {
        assert_eq!(statement("LISTEN", "jobs"), "LISTEN \"jobs\"");
        assert_eq!(statement("UNLISTEN", "Jobs"), "UNLISTEN \"Jobs\"");
        assert_eq!(statement("LISTEN", "a\"b"), "LISTEN \"a\"\"b\"");
        assert_eq!(statement("LISTEN", "việc"), "LISTEN \"việc\"");
    }

    #[test]
    fn channel_names_postgres_would_change_are_refused() {
        assert!(check_channel("jobs").is_ok());
        assert!(check_channel(&"x".repeat(63)).is_ok());
        for bad in ["", "a\0b", &"x".repeat(64)] {
            let e = check_channel(bad).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Statement);
            assert!(e.to_string().contains("GIONG-E3011"), "{e}");
        }
    }

    #[test]
    fn the_inbox_throws_away_what_waits_beyond_its_limit_and_says_so() {
        let one = std::mem::size_of::<Notification>() + "c".len() + "p".len();
        let mut inbox = Inbox::new(2 * one);
        inbox.push(1, "c", "p");
        inbox.push(2, "c", "p");
        inbox.push(3, "c", "p");
        assert!(matches!(inbox.take(), Some(Next::Missed)));
        assert!(inbox.take().is_none(), "the ones waiting were thrown away");
        inbox.push(4, "c", "p");
        match inbox.take() {
            Some(Next::Notification(n)) => assert_eq!(n.process_id(), 4),
            _ => panic!("the notification after the loss is kept"),
        }
        assert_eq!(inbox.bytes, 0);
    }

    #[test]
    fn the_pause_between_attempts_grows_and_stays_bounded() {
        assert!(backoff(1) <= Duration::from_millis(100));
        assert!(backoff(1) >= Duration::from_millis(50));
        for f in [7, 8, 100, u32::MAX] {
            assert!(backoff(f) <= Duration::from_secs(5));
            assert!(backoff(f) >= Duration::from_millis(2500));
        }
    }
}
