# giong-redis

A Redis client and connection pool for the [giong](../README.md) runtime. It speaks RESP3 itself, encrypts with [`giong-tls`](../giong-tls/README.md), and depends on nothing from the Tokio ecosystem.

```toml
[dependencies]
giong = "1.6.46"
giong-redis = "1.6.46"
```

```rust,no_run
use std::time::Duration;
use giong_redis::{cmd, Client, Config};

fn main() -> Result<(), giong_redis::Error> {
    let config = Config::from_url("redis://localhost:6379")?;
    giong::block_on(async {
        let client = Client::connect(&config).await?;
        client.set_ex("session:42", "data", Duration::from_secs(3600)).await?;
        let session: Option<String> = client.get("session:42").await?;
        // Any command, read as the type asked for.
        let top: Vec<(String, f64)> = client
            .query(&cmd("ZRANGE").arg("leaders").arg(0).arg(9).arg("REV").arg("WITHSCORES"))
            .await?;
        println!("{session:?} {top:?}");
        Ok(())
    })
}
```

In a service, make one `Pool` per worker. Nothing is shared between threads, so nothing is locked:

```rust,no_run
use giong_redis::{Config, Pool};

fn main() -> std::io::Result<()> {
    let config = Config::from_url("redis://cache.internal:6379")?;
    giong::Builder::new().build()?.run(move |_worker| {
        let pool = Pool::new(config.clone(), 2);
        async move {
            // ... serve requests, each one calling pool.get(..), pool.incr(..) ...
            let hits = pool.incr("hits", 1).await.unwrap();
            println!("{hits} hits");
        }
    })
}
```

## What it does

- **Pipelining across tasks.** Tasks that share a connection send their commands together, and one round trip answers all of them, with no lock and no task in between. One connection serves hundreds of concurrent tasks.
- **Any command, read as the Rust type asked for.** `cmd("ZADD").arg(key).arg(score).arg(member)` builds a command; the reply converts to `Option<String>`, `i64`, `bool`, `Vec<u8>`, `Vec<T>`, `HashMap`, `BTreeSet`, tuples or `Value`. Methods for the everyday commands (`get`, `set`, `set_ex`, `incr`, `hgetall`...).
- **Pipelines and transactions.** `Pipeline` sends several commands at once; `.atomic()` wraps them in `MULTI`/`EXEC`. `watch` gives optimistic transactions with `WATCH`.
- **Commands that would break sharing are refused before they are sent**, with what to use instead. On a shared connection, `SELECT` would move every task to another database, `MULTI` would pull their commands into a transaction, and `BLPOP` would hold them all up for seconds; other clients let that happen.
- **Pub/Sub** on a connection of its own, with patterns. Waiting for a message can be cancelled (a timeout, a `select`) without losing one.
- **A pool per worker.** Commands share the least busy connection and steer away from one stuck behind a slow command; `take()` gives a task a connection to itself, for `WATCH` and blocking commands, in turn even when shared commands keep the pool busy. Connections that close, or whose server became a replica after a failover (`READONLY`), are replaced.
- **Limits everywhere,** all finite by default: connecting, every reply, the size of a reply, waiting for the pool. A reply that times out or is too large fails alone: the connection stays usable for the other tasks.
- **Errors that say what to do,** with the server's error code (`WRONGTYPE`, `NOSCRIPT`...) to match on.
- **ACL users, TLS (always verified), Unix sockets,** and connection URLs.
- **Redis Sentinel,** with the `sentinel` feature: every connection asks the sentinels where the primary is and checks it, and a pool leaves the old primary as soon as a failover is announced ([Redis Sentinel](#redis-sentinel)).
- **Redis Cluster,** with the `cluster` feature: each command goes to the primary serving its keys, found from the server's own command table; pipelines span nodes; resharding and failovers are followed by themselves ([Redis Cluster](#redis-cluster)).

RESP3 needs Redis 6 or later; Valkey works too.

## Connecting

```rust
use std::time::Duration;
use giong_redis::{Config, Error};

fn configs() -> Result<(), Error> {
    let config = Config::from_url("rediss://app:secret@cache.internal:6380/2")?;

    let same_place = Config::new()
        .host("cache.internal")
        .port(6380)
        .user("app")
        .password("secret")
        .database(2)
        .response_timeout(Duration::from_millis(500));
    let _ = (config, same_place);
    Ok(())
}
```

A URL is `redis://user:password@host:port/database?param=value`, `rediss://` for TLS, and `redis+unix:///run/redis/redis.sock?db=2` (or `unix://`) for a Unix socket; in code, a host starting with `/` is a socket. `redis://:secret@host` gives a password alone, for `requirepass`. The parameters understood are `db`, `client-name`, `connect-timeout` and `response-timeout` (seconds, as `0.5`), `cacert` (a PEM file of the authorities to trust, for `rediss://`), and `tls=disable` (see below). Any other parameter is an error, not silently ignored.

A connection logs in, names itself and selects its database once, when it opens (`HELLO 3 AUTH ... SETNAME ...`, then `SELECT`), in one round trip.

**TLS** is used for `rediss://` and when `Config::tls` asks for it: the server's certificate is checked against the certificate authorities installed on the machine, or the ones given (`Tls::Verify(TlsConnector::with_root_pem(..)?)`), and against the host name. There is no setting that skips the check. `redis://` and Unix sockets do not use TLS.

**Without TLS compiled in.** TLS is the `tls` feature, on by default. A service that reaches Redis only over a Unix socket, on this machine or on a network it trusts can leave it out, and giong-tls, rustls and *ring* are then not compiled:

```toml
giong-redis = { version = "1.6", default-features = false }
```

Without it, `Tls::Verify` and `TlsConnector` do not exist, and a `rediss://` URL (or `rediss+sentinel://`) fails with [E3201](../docs/errors/E3201.md) naming the feature. Everything else works as with it, the refusal to send a password in clear text to another machine included.

**A password is not sent in clear text to another machine.** With a password, a `redis://` connection to anything but a loopback address or a Unix socket fails as it opens ([E3201](../docs/errors/E3201.md)), since anyone on the path could read the `AUTH`. Use `rediss://`, or, on a network you trust, say so: `?tls=disable` in the URL, `Config::tls(Tls::Disable)` in code.

## Sharing a connection

Every method of `Client` that sends a command takes `&self`, so tasks share one by cloning an `Rc` or by holding a reference, and their commands are pipelined. A few commands change the connection itself, for every task on it, and are refused (`ErrorKind::Command`, before anything is sent):

| Command | Use instead |
|---|---|
| `MULTI`, `EXEC`, `DISCARD` | `Pipeline::new().add(..).atomic()` |
| `WATCH`, `UNWATCH` | `client.watch(&keys)`, on a connection the task has to itself (`pool.take()`) |
| `SELECT` | `Config::database` |
| `AUTH`, `HELLO` | `Config::user` and `Config::password` |
| `SUBSCRIBE`, `PSUBSCRIBE`, `SSUBSCRIBE` and their opposites | `PubSub::connect` |
| `BLPOP`, `BRPOP`, `BLMOVE`, `BZPOPMIN`, `XREAD ... BLOCK`, `WAIT`... | `client.query_blocking(..)`, which takes `&mut self` |
| `MONITOR`, `SYNC`, `PSYNC`, `REPLCONF`, `QUIT`, `RESET`, `CLIENT REPLY` | Nothing: they make no sense on a shared connection. |

A blocking command inside an atomic pipeline does not block (Redis runs it with a timeout of zero), so it is allowed there.

```rust,no_run
use giong_redis::{cmd, Error, Pipeline, Pool};

async fn demo(pool: &Pool) -> Result<(), Error> {
    // One round trip, run as one transaction.
    let (count, _): (i64, bool) = pool
        .pipeline(
            &Pipeline::new()
                .add(cmd("INCR").arg("visits"))
                .add(cmd("EXPIRE").arg("visits").arg(60))
                .atomic(),
        )
        .await?;

    // A job queue: a connection to itself, waiting up to 10 seconds.
    let mut conn = pool.take().await?;
    let job: Option<(String, String)> = conn
        .query_blocking(&cmd("BRPOP").arg("jobs").arg(10))
        .await?;
    println!("{count} visits, job {job:?}");
    Ok(())
}
```

## API

| | |
|---|---|
| `Client::connect(&config)` | Opens a connection: TCP or Unix socket, TLS, `HELLO`, `SELECT`, all within `connect_timeout`. |
| `client.query::<T>(&cmd(..).arg(..))` | Any command, its reply converted to `T`. |
| `client.get`, `set`, `set_ex`, `set_nx`, `del`, `exists`, `expire`, `incr`, `mget`, `hget`, `hset`, `hgetall`, `publish`, `ping` | The everyday commands, with typed arguments and replies. |
| `client.pipeline::<T>(&pipeline)` | Several commands in one write; `T` reads the array of their replies (a tuple, a `Vec`...). A command that failed fails the conversion with its error; read the replies as `Vec<Value>` to see each one. With `.atomic()`, a transaction. |
| `client.watch(&keys)` | `WATCH`, then `watch.query(..)` to read and `watch.exec(&pipeline)` to run a transaction, which returns `None` when a watched key changed. Dropping the `Watch`, or the `watch` call before it returns, sends `UNWATCH`. |
| `client.query_blocking(..)` | A blocking command, without the response timeout (its own timeout argument bounds it). |
| `client.server_version()`, `server_name()`, `connection_id()` | What the server said when connecting; the id is the one `CLIENT KILL ID` takes. |
| `client.is_closed()`, `client.in_flight()` | Whether the connection is closed; how many commands are waiting for their reply. |
| `PubSub::connect(&config)` | A connection for subscriptions. `subscribe`, `psubscribe`, `unsubscribe`, `punsubscribe`, each returning once the server confirmed it; `next_message()` returns a `Message` with `channel()`, `pattern()` and `payload()`. |
| `Pool::new(config, max_size)` | A pool for the current worker. Connections are opened when needed, up to `max_size`. |
| `.wait_timeout(duration)` | How long `take()` and the command methods wait when every connection is taken, 5 s by default. |
| `.idle_timeout(duration)`, `.max_lifetime(duration)` | Close a connection unused for this long (10 min by default); replace one older than this (30 min, less up to 10% so that connections opened together are not replaced together). |
| `pool.query(..)`, `pool.pipeline(..)` and the command methods | Run on the least busy connection, pipelined with other tasks' commands. |
| `pool.take()` | A `PooledClient` for this task alone, which derefs to `Client`. For `WATCH` and blocking commands. When the pool is full, tasks waiting here are served in order: a connection is set aside for the first, shared commands go to the others (they keep at least one unless `max_size` is 1), and it is handed over once the commands already on it are answered. A connection whose blocking command was cancelled while still running is closed instead of coming back. |
| `pool.stats()` | Connections open, taken, being opened; commands in flight; tasks waiting; and counters for connections opened, connect errors, wait timeouts and connections recycled. |
| `Config::sentinels(master, &[addr, ..])`, `.sentinel_password(..)` | With the `sentinel` feature: find the primary through these sentinels before each connection (see [Redis Sentinel](#redis-sentinel)); `redis+sentinel://` URLs say the same. |
| `Cluster::connect(&[config, ..])` | With the `cluster` feature: a Redis Cluster, reached through one of the seeds (see [Redis Cluster](#redis-cluster)). `query`, `pipeline` and the command methods, each command sent to the primary serving its keys; `query_all(..)` to every primary; `client_for(key)` a `Client` of its own on the primary serving `key`, for `WATCH` and blocking commands; `primaries()`. |

A `Client` belongs to the worker that opened it (it is not `Send`, like everything in giong).

## Types

Arguments are anything that implements `ToArg`: strings, byte slices and vectors, integers, floats, and references to them. Implement it for your own types, such as typed keys: whatever `write_arg` writes, in as many pieces as it likes, is sent as one argument.

```rust
use giong_redis::{ArgWriter, ToArg};

struct SessionKey(u64);

impl ToArg for SessionKey {
    fn write_arg(&self, out: &mut ArgWriter<'_>) {
        out.write(b"session:");
        self.0.write_arg(out); // "session:42", one argument
    }
}
```

Replies convert with `FromValue`:

| Rust | Reads |
|---|---|
| `Option<T>` | Nil as `None`, anything else as `T`. A missing key read into a type that is not an `Option` is an error that says so. |
| `String`, `Vec<u8>` | Bulk, simple and verbatim strings; `String` only if they are UTF-8, `Vec<u8>` always. |
| `i8` ... `i128`, `u8` ... `u64` | Integers, and strings that hold one, when the value fits. |
| `f64`, `f32` | Doubles (RESP3), integers, and strings that hold a number (`ZSCORE`'s reply). |
| `bool` | Booleans, and the integers 0 and 1 (`EXISTS`, `SISMEMBER`). |
| `()` | Any reply but an error, discarded (`OK`). |
| `Vec<T>`, `HashSet<T>`, `BTreeSet<T>` | Arrays and sets; a map as `(key, value)` pairs. |
| `HashMap<K, V>`, `BTreeMap<K, V>` | Maps (`HGETALL`, `CONFIG GET`), and flat arrays of keys and values (a stream entry's fields). |
| Tuples of 1 to 6 | An array of exactly that many replies (`(String, f64)` for `WITHSCORES` pairs). |
| `Value` | Any reply, as it arrived. `#[non_exhaustive]`: a `match` on it needs a `_` arm, so that a later RESP type is not a breaking change. |

A conversion never loses anything silently: a number that does not fit, bytes that are not UTF-8, or an array of the wrong length fails with `ErrorKind::Type` and names what arrived and what to read it as. Implement `FromValue` for your own types.

## Errors

`Error` is cheap to clone, implements `std::error::Error`, and converts into `io::Error`. `error.kind()` says what went wrong. Each kind has a giong error code, shown in front of the message and linked to its page in [docs/errors](../docs/errors/README.md) (`GIONG-E3204: WRONGTYPE Operation against a key holding the wrong kind of value. See …`); after `?` into an `io::Error`, `giong::error::code(&err)` finds it:

| `ErrorKind` | Code | Meaning |
|---|---|---|
| `Config` | [E3201](../docs/errors/E3201.md) | The configuration or URL is not valid. |
| `Connect` | [E3202](../docs/errors/E3202.md) | Name resolution, TCP, TLS, the handshake, or the connect timeout. Also a server older than Redis 6, a database number the server does not have, and, with sentinels, no primary found (the message says what each sentinel answered). |
| `Auth` | [E3203](../docs/errors/E3203.md) | The server refused the user name or the password; with sentinels, also every sentinel refusing `sentinel_password`. |
| `Server` | [E3204](../docs/errors/E3204.md) | The server answered with an error; `error.server_code()` is its code (`ERR`, `WRONGTYPE`, `NOSCRIPT`, `READONLY`...). |
| `Type` | [E3205](../docs/errors/E3205.md) | A reply could not be converted to the Rust type asked for. |
| `Command` | [E3206](../docs/errors/E3206.md) | The command would break sharing the connection, and was not sent; the message says what to use instead. |
| `TooLarge` | [E3207](../docs/errors/E3207.md) | The reply was larger than `max_reply_size`. The connection stays usable. |
| `Closed` | [E3208](../docs/errors/E3208.md) | The connection is closed. A `Pool` replaces it by itself. |
| `PoolTimeout` | [E3209](../docs/errors/E3209.md) | No pooled connection became free within `wait_timeout`. |
| `Protocol` | [E3210](../docs/errors/E3210.md) | The server sent something that is not RESP3. The connection is closed. |
| `Timeout` | [E3211](../docs/errors/E3211.md) | No reply within `response_timeout`. The command may still have run; the connection stays usable. |
| `CrossSlot` | [E3212](../docs/errors/E3212.md) | `Cluster`: the keys of a command, or of an atomic pipeline, are in different hash slots. Nothing was sent; give them a common hash tag (`{user:42}:cart`). |
| `Cluster` | [E3213](../docs/errors/E3213.md) | `Cluster`: no node serves the slot, the command was redirected too often, or no node gave the slot map. Transient. |

`error.is_transient()` is true for errors worth retrying after a pause: connecting, a closed connection, timeouts, and the server's `LOADING`, `BUSY`, `TRYAGAIN`, `MASTERDOWN` and `CLUSTERDOWN`. An error from the server affects only its own command: the commands that other tasks pipelined on the same connection get their own replies.

## Limits

| Setting | Default | What happens at the limit |
|---|---|---|
| `Config::connect_timeout` | 10 s | `ErrorKind::Connect`, "connect timeout". |
| `Config::response_timeout` | 30 s | `ErrorKind::Timeout` for that command; its reply is thrown away when it comes, and the connection goes on. Set it near what the caller can wait, such as 500 ms for a cache. |
| `Config::max_reply_size` | 64 MiB | `ErrorKind::TooLarge`; the reply is read and thrown away as it arrives, without being held in memory. A reply counts for its bytes plus 48 for each element, the `Value` it becomes, so the limit bounds the memory a reply takes: a million 10-byte members are 17 MB as sent and count for 65 MB. |
| `Pool::wait_timeout` | 5 s | `ErrorKind::PoolTimeout`. |
| `Pool::idle_timeout` | 10 min | The connection is closed. |
| `Pool::max_lifetime` | 30 min, less up to 10% | The connection takes no new command and is closed once the ones on it are answered (one taken with `take()`, when it comes back); a new one is opened when needed. |

Replies nested more than 128 deep, and lines over 1 MiB (an error message, a number), are refused as protocol errors.

## Performance

Measured with `bench/redis.sh` against redis-rs 1.8.1 (a `MultiplexedConnection`) and fred 10.1.0 (a `Client`, with its automatic pipelining), both on Tokio 1.54 with a current-thread runtime. All three pipeline the commands of tasks that share a connection. redis-rs and fred run with their default sockets, which leave Nagle's algorithm on; giong-redis turns it off (`TCP_NODELAY`). How much that costs them was not measured. Each client runs on one core; Redis 7.0.15 (no persistence, `io-threads 3`) runs on the other three cores of a 4-vCPU virtual machine (Xeon 2.1 GHz, Linux 6.18), reached over TCP on 127.0.0.1. 64 tasks send commands back to back: `GET` and `SET` of a 64-byte value, `GET` of an 8 KiB value, and `MGET` of ten 64-byte values. Medians of 5 rounds of 5 s, commands per second; `µs/op` is the client core's time per command (user and system).

One connection shared by the 64 tasks:

| Client | `GET` | p99 | µs/op | `SET` | µs/op | `GET` 8 KiB | µs/op | `MGET` ×10 | µs/op |
|---|---|---|---|---|---|---|---|---|---|
| **giong-redis** | **640k** | **186 µs** | **0.80** | **565k** | **0.83** | **375k** | **2.38** | **268k** | **1.75** |
| redis-rs | 492k | 248 µs | 1.59 | 493k | 1.52 | 151k | 5.42 | 166k | 4.16 |
| fred | 351k | 347 µs | 2.22 | 316k | 2.37 | 126k | 5.95 | 117k | 6.17 |

Four connections (giong-redis's `Pool` of 4; four of the others', task `t` on number `t % 4`):

| Client | `GET` | p99 | µs/op | `SET` | µs/op | `GET` 8 KiB | µs/op | `MGET` ×10 | µs/op |
|---|---|---|---|---|---|---|---|---|---|
| **giong-redis** | **848k** | **159 µs** | **1.06** | **842k** | **1.03** | **345k** | **2.67** | **375k** | **2.03** |
| redis-rs | 483k | 278 µs | 2.01 | 516k | 1.88 | 276k | 3.52 | 209k | 4.68 |
| fred | 345k | 344 µs | 2.84 | 328k | 2.99 | 181k | 5.40 | 158k | 6.20 |

- **Small commands: 1.1 to 1.8 times redis-rs, at 42% to 55% of its CPU time per command.** With one connection none of the clients is held back by its core (giong-redis uses about half of it): the round trip is the limit, and giong-redis's is shorter, so its tasks send more. With four connections, redis-rs and fred use all of their core (97–98%), and giong-redis does 1.6 to 1.8 times redis-rs.
- **Large values are copied once on the way in.** For 8 KiB values much of the client's core is time in the kernel, receiving the data. giong-redis has the kernel write replies straight into the connection's read buffer (up to 64 KiB per receive), where reading through the runtime's pooled buffers copied each byte twice; that took four connections from 259k to 345k per second, 1.25 times redis-rs (276k). One connection does 2.5 times redis-rs.
- **How many connections.** The server above has I/O threads; most run without them, as Redis does by default. Against Redis without I/O threads (`bench/results/redis/no-io-threads.txt`), giong-redis reads 645k `GET`s per second with one connection, 925k with two, and 845k with four; the server's single thread is then the limit. So a `Pool` of one or two connections per worker is enough for one Redis server, and more only add to its work. redis-rs does best with two too, 542k.

Cutting the client's own cost per command took the profile further than the first version: the command methods write their command straight into the connection's buffer, with no allocation; a reply is not kept in a `Vec` of its own; the read buffer moves what is left of a reply only when it is short of room, instead of on every read; and each connection has one timer, set for the oldest command waiting, instead of one per command (a test checks that every command still times out on its own deadline, and never early). Together they took `GET` with four connections from 660k to 881k per second.

Not measured: a server on another machine (network latency, where pipelining matters more), Redis 7.2 and later, Valkey, TLS, more than one client core, `fred` with its own pool type. Results are in `bench/results/redis/`.

## Redis Sentinel

With the `sentinel` feature (off by default), a `Config` can name the sentinels that watch a primary instead of the primary itself. `Client::connect`, a `Pool` and `PubSub::connect` then ask the sentinels where the primary is before each connection:

```toml
giong-redis = { version = "1.6", features = ["sentinel"] }
```

```rust,ignore
use giong_redis::{Client, Config, Pool};

let config = Config::from_url("rediss://app:secret@cache")?
    .sentinels("mymaster", &["10.0.0.1:26379", "10.0.0.2:26379", "10.0.0.3:26379"])
    .sentinel_password("sentinel-secret");
// The same, as a URL:
let config = Config::from_url(
    "rediss+sentinel://app:secret@10.0.0.1,10.0.0.2,10.0.0.3/mymaster?sentinel-password=sentinel-secret",
)?;
let pool = Pool::new(config.clone(), 2);
pool.set("greeting", "hello").await?;
```

- **Each connection goes to the primary.** The sentinels are asked in turn (`SENTINEL GET-MASTER-ADDR-BY-NAME`), starting with the one that answered last or that a pool listens to; a sentinel that does not answer gets its share of the connect timeout before the next is asked. The server named is then checked with `ROLE`: during a failover a sentinel may still name the old primary, now a replica, and connecting asks again (25 ms, doubling to 1 s) until the connect timeout rather than use it.
- **A pool follows failovers at once.** It listens to every sentinel for `+switch-master`, on a connection to each, so that one which is frozen or cut off hides nothing, and asks it where the primary is when it begins to listen; when the failover is announced, or was before that, its connections to the old primary take no new command and close once the commands already on them are answered, and the next command opens a connection to the new primary. In the tests, a pool was on the new primary under a millisecond after the sentinels named it; without listening it stayed on the old primary, which still took writes, for 10 s, until the sentinels turned that one into a replica. A failover while no sentinel can be reached is still followed, when one can be reached again, or when the old primary's connections close or answer `READONLY`.
- **A sentinel that is behind** (cut off from the others, or not told of the last failover yet) goes on naming the old primary. `SENTINEL MASTER` tells the `config-epoch` with the address, so a pool that goes on to such a sentinel sees that it knows less than the last one, and keeps its connections. It listens to that one only until it finds one that is not behind: meanwhile it asks all of them in turn, after 25 ms at first and every 5 s later on. One that was behind when the pool began, or is cut off while the pool listens to it, is not seen to be: the pool then learns of a failover when that sentinel does, or when it goes on to the next. Nor is it seen as a connection is opened, which goes to the first server named that says it is a primary, as the old one does at first: when the sentinel that the pool listens to cannot be reached, one that is behind can still lead a new connection there. The pool leaves that connection as it begins to listen to a sentinel that is not behind. Sentinels that were all set up anew, with their epochs back at 0, count as behind until they announce a failover, which is followed. Sentinels with an ACL of their own have to allow `SENTINEL MASTER` to the client's user: without it the pool believes what they answer until they announce a failover, and only what they announce after that.
- **A `Client` stays where it connected.** After a failover its commands fail (`Closed`, or `READONLY`), and a new `Client::connect` reaches the new primary. A `PubSub` likewise: subscribe again on a new one.
- **Settings.** The user, password, database, TLS and limits are the primary's. The sentinels are reached with the same TLS (checked against each sentinel's host name) and the same timeouts, and logged in to with `sentinel_password` alone: the primary's password is never sent to them. A sentinel's password is no more sent in clear text to another machine than the server's (see [Limits](#limits)).
- **Errors.** No primary found is `Connect` (`GIONG-E3202`), with what each sentinel answered; every sentinel refusing the password is `Auth`; an address that cannot be read is `Config`.
- **The sentinels are believed.** They in turn believe what is published on the primary's `__sentinel__:hello` channel, so a user that may publish there can send every client, with its password, to a server of its choice. Before you hand a connection or a pool to code you do not trust, leave that channel out of its user's ACL (`resetchannels`, then the channels it needs), or, with capability grants (giong's feature `grants`), make the pool under a grant that lists the sentinels and the servers: a pool connects under the grants it was made under, whoever uses it. The sentinels name the primary by address, so the rule is for that: a range of the servers' network and port. For rules by name they have to be set up for names (`sentinel resolve-hostnames yes`, `sentinel announce-hostnames yes`, `sentinel monitor` with a name), and so has every server that can become the primary (`replica-announce-ip <name>`). A primary that the grant refuses is an error at once, unless asking again may find another: where a sentinel is out of reach, or names a server that is down or a replica, that is done until the connect timeout, and the refusal is in the text of the error (`GIONG-E3202`).

Not there yet for Sentinel: reading from replicas through the sentinels, and sentinels behind a Unix socket.

## Redis Cluster

With the `cluster` feature (off by default; without it, nothing of it is compiled, and a `MOVED` or `ASK` reply is an error that names the feature), `Cluster` talks to a Redis Cluster or Valkey cluster, such as a managed one in cluster mode:

```toml
giong-redis = { version = "1.6", features = ["cluster"] }
```

```rust,ignore
use giong_redis::{cmd, Cluster, Config, Pipeline};

let cluster = Cluster::connect(&[Config::from_url("rediss://app:secret@cache.internal:6379")?]).await?;
cluster.set("user:{42}:name", "Ann").await?;
let orders: i64 = cluster.incr("user:{42}:orders", 1).await?;
// A pipeline may span nodes: each node gets its part, all at once.
let (a, b): (Option<String>, Option<String>) = cluster
    .pipeline(&Pipeline::new().add(cmd("GET").arg("a")).add(cmd("GET").arg("b")))
    .await?;
// Commands for one node each, such as loading a script everywhere.
let shas: Vec<String> = cluster.query_all(&cmd("SCRIPT").arg("LOAD").arg(lua)).await?;
// WATCH and blocking commands: a connection of its own.
let mut conn = cluster.client_for("jobs").await?;
let job: Option<(String, String)> = conn.query_blocking(&cmd("BLPOP").arg("jobs").arg(5)).await?;
```

- **One seed is enough.** `Cluster::connect` reads which primary serves which of the 16384 slots (`CLUSTER SLOTS`) and the server's command table (`COMMAND`) from the first seed that answers; every node is then reached with that seed's settings (user, password, TLS, timeouts, limits), its host and port as the cluster announces them, and TLS checked against that host. Database 0 only, as in any cluster.
- **Routing.** The keys of each command are found from the server's own command table (the key specifications of Redis 7 and Valkey, or `COMMAND GETKEYS` on Redis 6 for the commands whose keys move), so scripts (`EVAL script 2 k1 k2`), streams (`XREAD ... STREAMS`) and module commands go to the right node. A command without keys goes to any primary. The keys of one command, or of an atomic pipeline, must share a slot: keys with the same hash tag do (`{user:42}:cart`, `{user:42}:orders`); otherwise the command fails with `CrossSlot` and nothing is sent. A pipeline that is not atomic may span slots.
- **One connection per primary, shared** by every task of the worker, with the same pipelining across tasks as a `Client`: open one `Cluster` per worker. A node's connection is opened by the first command that needs it, once, however many tasks need it at that moment.
- **Changes in the cluster are followed.** A command that reaches a node no longer serving its slot is redirected: `MOVED` updates the slot and the map is read again in the background, `ASK` (a slot being moved) sends it to the importing node after `ASKING`, and `TRYAGAIN` and `CLUSTERDOWN` are tried again after a short wait (25 ms, doubling). A failover is followed the same way. After five redirections or tries the command fails with `Cluster` (transient). A command in flight when its node's connection breaks fails with `Closed`, since it may have run; the next command connects again.
- **Only to nodes of the cluster.** A script can answer with a text that looks like a redirection (`redis.error_reply('MOVED 0 192.0.2.1:6379')`), and every connection starts with the password. So a redirection is followed to a node the slot map has, or one that the node redirecting lists (`CLUSTER SLOTS`, `CLUSTER NODES`: an address, a host name, or the port alone where the cluster announces no hosts); any other comes back as the server's error. A user whose ACL refuses `CLUSTER NODES` gets such an error for keys already moved to a node that serves no slot yet. What the nodes list is up to their administrators (`CONFIG SET cluster-announce-ip`, `CLUSTER MEET`): give code you do not trust a cluster logged in as a user without `@admin`. With capability grants (giong's feature `grants`), the rule for the seed's name does not give the nodes, which the cluster announces by address: add a range for their network and port, or have them announce host names (`cluster-announce-hostname`, `cluster-preferred-endpoint-type hostname`).
- `ASKING`, `READONLY` and `READWRITE` are refused, like the commands a `Client` refuses: `Cluster` sends `ASKING` itself, and reads from primaries.

Not there yet for clusters: reading from replicas, sharded Pub/Sub (`SSUBSCRIBE`; `publish` works, any node passes it on to the whole cluster), and a `SCAN` over every node. A cluster fails over by itself: `Cluster::connect` refuses a seed with sentinels.

## Not there yet

Reading from replicas through Sentinel, client-side caching (`CLIENT TRACKING` can be turned on with `query`, but a `Client` passes over the invalidations it brings), sharded Pub/Sub (`SSUBSCRIBE`), RESP2-only servers (Redis 5 and older), and streaming a large reply in pieces (a reply is collected in full, up to `max_reply_size`). Proxies that do not pass `HELLO 3` on (twemproxy, Envoy's Redis proxy) cannot be used, since the client speaks RESP3 only. An independent review before 1.0 found problems that have since been fixed (see the [changelog](../CHANGELOG.md)); the crate has had no outside security audit.

## Tests

`cargo test -p giong-redis`: 48 tests against a real Redis server that the test binary starts for itself (a throwaway directory, listening on 127.0.0.1, a TLS port with a certificate from a test authority, and a Unix socket, with an ACL user besides the default one): strings, numbers and missing keys; every RESP3 reply type read into the Rust types; 200 tasks sharing one connection, each getting its own replies; typed keys written in pieces, and a `ToArg` that panics half way, on a shared connection, leaving every other task its own reply; server errors with their codes, leaving the connection usable; pipelines, transactions and a transaction the server refuses as it is queued; `WATCH` when a key changed and when it did not, and an atomic pipeline refusing to report success when a watch left behind stopped it; every command that would break sharing refused before sending; blocking commands on a connection of their own; a reply over the size limit failing alone; client-side caching invalidations over the size limit passed over, not taken for replies; the response timeout, with the late reply thrown away; commands queued behind one that gets no answer each timing out on their own deadline, never early (against a scripted server); commands waiting, then failing unsent, rather than piling up when a server stops reading; a dropped client closing though the server keeps its side open; a connection the server kills; ACL users and wrong passwords; the database and the client name; Unix sockets and TLS, against the right and the wrong authority, and TLS sent to the plain port and plain to the TLS port; connecting to a closed port, a silent server and a missing socket, fast and with a reason; a server that is not Redis; the pool (sharing a few connections among many tasks, `take()` and the return, a connection left in a cancelled blocking command closed rather than shared, a `watch` cancelled before its reply leaving no `WATCH` behind, a task waiting to take a connection woken when a dropped command frees it, connections the server closed replaced, a pool that cannot connect, `take()` served in order within milliseconds while 32 tasks keep a full pool busy, a taker giving up leaving no connection set aside, `wait_timeout(Duration::MAX)`, a connection whose server became a replica replaced, idle connections closed while a busy one is kept, and old ones replaced under load and when they come back from `take()`, and lifetimes too long for the clock); and Pub/Sub (channels and patterns, binary payloads, waiting cancelled without losing a message, a subscriber whose connection was killed, a late confirmation for another channel not taken for this one). With the `cluster` feature, 14 more against Redis Clusters each test starts for itself (three primaries, with a replica each for the failover test), two of them against nodes that the test plays: 300 keys on the nodes that serve them; keys found for scripts, streams, `MSET` and subcommands; keys in different slots refused before sending; pipelines over every node in order, a command's error in its place, atomic pipelines within one slot; 64 tasks on one connection per node; scripts loaded on every primary; a blocking command on a connection of its own; a slot moved under the client (a new key created through `ASK`, then `MOVED` once the slot moved, for single commands and pipelines); the first slot of a node that had none, in clusters that announce addresses, host names and neither; a `MOVED` and an `ASK` that a script made up, to an address the nodes were told to meet, not followed; a manual failover, then the new primary killed and its replica taking over, every failure on the way transient; commands and pipelines dropped at random points, many while the connections to the nodes are being opened, leaving the cluster usable; a node that goes away after it redirected; the first connection and the slot map outside the budget of the task that needed them first; and seeds that refuse, a database other than 0, and a server outside any cluster. With the `sentinel` feature, 11 more against a primary, a replica and three sentinels each test starts for itself, or sentinels that the test plays: a `Client`, a `Pool` and a `PubSub` on the primary, then a failover after which new connections and the pool are on the new primary (the pool within 5 s, under a millisecond here) and the pool's watch on the sentinels ends with it; a `redis+sentinel://` URL with the sentinels' password and a database, and a missing or wrong password refused at once; a master no sentinel monitors, a server given as a sentinel and a dead port (with what each answered), a good sentinel found behind them, and addresses that cannot be read; a server the sentinels name that is a replica, not used; cancelled connects leaving no connection to the sentinels; a failover before the pool has subscribed; a sentinel that has not heard of the last one, not believed, and left for a better one after an outage of that one or of both, or once it has caught up without an event; a connection opened after a failover, or while one was announced, not led back by a sentinel that is behind, and one that was, while no other could be reached, left again; and one that ends each subscription, not asked in a loop. 38 unit tests: command encoding (arguments written in pieces or not at all) and the refusals, URLs, error codes, the reply parser for every RESP3 type, attributes and pushes (a push behind attributes over the limit), replies cut anywhere and the size limit (each element counted for the value it becomes), the read buffer's memory, conversions; and 350,000 random inputs: replies, some behind attributes, cut at random places and read back with random limits and against a reading with no limit; damaged replies (an error, never a panic); URLs; and 20,000 scripts for a connection's reply matching (commands of every shape, dropped waiters, passed deadlines, push messages and replies over the limit among the replies), in which every command must get its own replies. With the `sentinel` feature, 4 more: sentinel addresses, `redis+sentinel://` URLs, a sentinel password kept from clear text, and the event of a failover with a master's whole name. With the `cluster` feature, 14 more: hash slots and hash tags against Redis' own values, keys found from Redis 7 and Redis 6 command tables, slot maps, redirections and the nodes a cluster lists, and 20,000 random command tables and command lines (keys found are arguments of the command, nothing panics). The fuzz targets in `fuzz/` (`replies`, `connection`, `url`, `cluster`) run the same checks. 15 documentation examples (16 with `sentinel`).

The tests find `redis-server` through `GIONG_REDIS_BIN` (the directory that holds it), `/usr/bin` or `PATH`. They skip when Redis is not installed, unless `GIONG_REDIS_REQUIRED=1` (CI sets it, and installs Ubuntu's Redis 7.0). They also pass under ThreadSanitizer and on the fallback io_uring setups (`scripts/check.sh tsan` and `fallback`). CI runs them against Redis 7.0 (Ubuntu's package) on every pull request, and against Redis 6.2, Redis 7.4 and Valkey 8.0 in its `servers` job.
