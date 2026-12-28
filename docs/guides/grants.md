# Limit what a piece of work may do

A service often runs code it trusts less than itself: a tool that an AI agent calls, a plug-in, a tenant's job, a handler whose arguments come from outside. A capability grant says which hosts, files, programs and secrets such work may use. giong refuses everything else where it would happen, whichever library asked for it.

Grants are behind giong's feature `grants`, off by default. What a rule allows, and what the text of one means, stays so for the rest of 1.x ([STABILITY.md](../STABILITY.md#capability-grants)). Secrets and the journal of decisions are behind `unstable-grants`, and may change in a minor release. What a grant guarantees, and what it cannot see (`std::net`, a C library, a program it allows), is in the [design](../design/capability-grants.md#threat-model-and-what-a-grant-guarantees).

```toml
giong = { version = "1.6", features = ["grants"] }
giong-http = { version = "1.6", features = ["client"] }
```

giong's feature is the one that counts: with it, giong and every companion crate that granted work can reach ask the grant. That holds for companion crates of the release that brought `grants` and for newer ones. An older one still builds with this giong, and hands granted work a connection that is open already without asking: run `cargo update` after you turn the feature on, and look at `cargo tree -i giong --depth 1`, which also has those that another dependency brings: the companion crates are released together with giong, so each of them has to show the version of giong itself. The feature `unstable-grants` of giong, giong-http, giong-tls, giong-postgres, giong-mysql and giong-redis is for secrets (`Secret`, `header_secret`, `password_secret`), and that of giong-mcp for its `grants` tool. The examples below that use a secret need it.

## One grant for each plug-in

Build a grant once, at start, and use it for each run. `grant.scope` takes a function, calls it under the grant and gives a future to await. It limits the work and does not end it: a task that the work started goes on afterwards, under the grant. The rules are in the words of the program: a name as the program writes it, a path as it is given to `giong::fs`, a program as it is given to `Command::new`.

```rust,no_run
use giong::grant::{self, Access, Grant, Secret};
use giong_http::client::Client;
use giong_web::Error;
use std::path::Path;

struct Grants {
    weather: Grant,
    docs: Grant,
    notes: Grant,
}

impl Grants {
    fn new(weather_key: Vec<u8>) -> std::io::Result<Grants> {
        let key = Secret::new("WEATHER_KEY", weather_key);
        Ok(Grants {
            // One host, and a key that goes to that host only.
            weather: Grant::builder("plugin:weather")
                .connect("api.weather.example:443")
                .secret(&key, "api.weather.example:443")
                .build()?,
            // One directory. It has to exist.
            docs: Grant::builder("plugin:docs")
                .files("/srv/docs", Access::ReadWrite)
                .build()?,
            // Nothing: it works with the pool it is given.
            notes: Grant::builder("plugin:notes").build()?,
        })
    }
}

// ---- the plug-ins: code that is not trusted ----

async fn weather(client: &Client, city: &str) -> Result<String, Error> {
    let answer = client
        .get(&format!("https://api.weather.example/v1/{city}"))
        // A handle. The work never sees the bytes.
        .header_secret("X-Api-Key", grant::secret("WEATHER_KEY")?)
        .send()
        .await?;
    Ok(answer.text()?.to_owned())
}

async fn read_doc(dir: &Path, name: &str) -> Result<Vec<u8>, Error> {
    // `name` may be `../../etc/passwd`: that is what the grant is for.
    Ok(giong::fs::read(dir.join(name)).await?)
}

async fn count_notes(pool: &giong_postgres::Pool) -> Result<i64, Error> {
    let row = pool.query_one("SELECT count(*) AS n FROM notes", &[]).await?;
    Ok(row.get("n")?)
}

// ---- the service ----

async fn all_three(
    grants: &Grants,
    client: &Client,
    pool: &giong_postgres::Pool,
) -> Result<(), Error> {
    grants.weather.scope(|| weather(client, "hue")).await?;
    let docs = Path::new("/srv/docs");
    grants.docs.scope(|| read_doc(docs, "a.txt")).await?;
    grants.notes.scope(|| count_notes(pool)).await?;
    Ok(())
}
```

- **An object is a capability.** The pool was made outside, so it connects as the service does, and the plug-in may use it for whatever its database user may do. The same goes for an open file or a connection. Give the work only what it may use. A pool that is *made* under a grant connects under that grant, whoever uses it. So does an `Endpoint` of giong-quic, which sends for all who use it: `connect` asks the caller's grants and those.
- **Everything inside inherits.** Tasks, task groups, lanes and runtimes that the work starts run under its grant, and keep it when the work itself has ended: a `task::Scope` inside ends them with it. A grant inside another narrows: an effect has to be allowed by every grant around it.
- **The call belongs to the work.** Some functions start before they are awaited, as `giong::spawn` does. Call them in the function that `scope` takes, not before it. A helper of your own is a plain function that returns what `scope` gives: an `async fn` calls it only when it is polled.
- **Return data.** A closure, a future or a waker that granted work hands out runs with the rights of whoever calls it.

## A grant for each request

As a middleware, the grant holds for the handler and for the middleware further in:

```rust
use giong::grant::{is_refusal, Grant};
use giong_web::{Error, Middleware, Next, Req, Request, Response, Router};

struct Granted(Grant);

impl<S: 'static> Middleware<S> for Granted {
    async fn call(&self, req: Req<S>, next: Next<'_, S>) -> Result<Response, Error> {
        Ok(self.0.scope(|| next.run(req)).await)
    }
}

/// Fetches what the request asks for: a request forgery waiting to happen.
async fn fetch(req: Req<()>) -> Result<Response, Error> {
    let host: String = req.param("host")?;
    giong::net::TcpStream::connect((&*host, 80)).await?;
    Ok(Response::text("reached"))
}

fn main() -> std::io::Result<()> {
    let grant = Grant::builder("fetch").connect("example.com:80").build()?;
    let app = Router::new()
        .get("/fetch/{host}", fetch)
        .layer(Granted(grant))
        .build(());
    let req = b"GET /fetch/169.254.169.254 HTTP/1.1\r\nHost: t\r\n\r\n";
    let answer = giong::block_on(app.handle(Request::from_bytes(req).unwrap()));
    assert_eq!(answer.status(), 500);
    // What a middleware further out sees.
    let error = Error::of(&answer).unwrap();
    assert!(error.source().is_some_and(|cause| is_refusal(cause)));
    Ok(())
}
```

A refusal is an error like any other, [GIONG-E0053](../errors/E0053.md): the client gets a `500` that says nothing of it, and the log has the grant, the effect and the target. It is not transient, so nothing is gained by trying again. The errors of giong's companion crates pass it on: `grant::is_refusal(&e)` finds it in the error of an HTTP request, a query or a gRPC call as in that of a file. The `Error` of giong-web is asked for its cause, as above.

## A grant in a durable workflow

A workflow of giong-durable runs in the context its engine was opened in, not under the grant of the task that calls it: after a crash that task is gone. So enter the grant in the workflow's code, around what a step does (`run.step("report", async |_| grant.scope(|| write_report()).await)`). The code runs again after a crash, and the grant with it. A step that is refused fails at once and is not tried again. Its error is kept as text, so that it is the same after a crash: ask `grant::is_refusal` inside the step, where it matters.

## Find the rules

Add `.audit()` to the builder and run the work, or its tests, once. Nothing is refused, and each rule that is missing is one line of JSON on stderr:

```json
{"giong":"grant-audit","grant":"plugin:docs","rule":"files /srv/docs read-only","for":"open /srv/docs/a.md"}
{"giong":"grant-audit","grant":"plugin:docs","rule":null,"why":"/srv/docs/x is a symbolic link"}
```

`rule` is a line for [`GrantBuilder::rules`](#rules-in-a-file), and in code the method of that name; `for` is what needed it first. `rule` is `null` where no rule gives it, and `why` says the reason: change the work, or do that part outside the grant. To get a draft of the text for one grant, with stderr in a file of its own (`2>audit.log`):

```sh
grep -h '^{"giong":"grant-audit"' audit.log |
  jq -r 'select(.grant == "plugin:docs") | .rule // empty' | sort -u
```

With one grant inside another, give both `.audit()`: a grant that refuses keeps the inner one from seeing more. The lines of each have its label, and that of a grant which was built under one that refuses comes after the other's: `service/plugin:docs`. This finds both: `select(.grant == "plugin:docs" or (.grant | endswith("/plugin:docs")))`. A line is written once in a process. After 1024 lines a label that has more to say has one more, which says so: give the grant the rules found so far, and run it again. (Grants built under one that refuses count for themselves: with a grant for each request around an audited one, each request writes its lines.)

**Read each line before you use it.** What the work tried is not what it needs: the input of the work chose the hosts and the paths, and may have come from outside. Then make the draft shorter:

- A file gives a rule for all of its directory. Name the directory that the work is for, in the place of several beneath it.
- `build` refuses a `read-only` line beneath a `read-write` one, and names all of them: leave them out. A line beneath another with the same access builds, and adds nothing.
- Where a name has a line with `connect_private` and one with `connect`, the first is enough.

Then drop `.audit()`.

Without `.audit()` the message of a refusal names the missing rule in the same words. With the feature `unstable-grants`, `giong::grant::recent_decisions()` reads the last refusals, and giong-mcp's `grants` tool shows them to a coding agent with the grants that are alive, each with its rule.

## Links

No path leaves the granted directory through a symbolic link. This version of giong refuses every path that goes through one, also where the link stays inside, and the path of a rule as well. So what work under one grant left behind does not lead work under another elsewhere. It means that some paths are written as where they lead:

| Path | What to do |
|---|---|
| `/srv/app/current`, the link of a deploy tool | resolve it once at start (`std::fs::canonicalize`), outside every grant, and use that path for the rule and for the work |
| `/tmp`, `/var` and `/etc` on macOS | `/private/tmp`, `/private/var`, `/private/etc` |
| `/var/run/app.sock` | `/run/app.sock` |
| files of a ConfigMap or a Secret volume of Kubernetes, and of `/etc/ssl/certs` | each file is a link: read or open them outside the grant, and hand in the bytes or the `File` |

The refusal of a rule says where its link leads.

## What `giong::fs` has no function for

There is no `create_dir_all`, `remove_dir_all`, `copy`, `canonicalize`, `hard_link`, `symlink` or `set_permissions` in `giong::fs`, and those of `std::fs` are not seen. Under a grant:

- Make a directory for each part of the path beneath the granted directory with `giong::fs::create_dir`, and take `AlreadyExists` for done. Copy with `read` and `write`, or from one open file to the other.
- For the rest ask first, then call `std::fs` in `giong::spawn_blocking`, with that same path: `check(Effect::write(&path))?` before `std::fs::remove_dir_all(&path)`. For the granted directory itself the answer is no, so a `root.join(name)` with an empty name does not take everything with it.
- `std::fs::create_dir_all` and `copy` follow a link that somebody puts on the way after you asked. Where other work may write to that directory, use `giong::fs`.
- Make no link whose target comes from outside: where it leads is not looked at. A hard link gives a file from elsewhere a name in the granted directory, and is then in it.

## On Windows

A grant on Windows has no rules for files and Unix sockets yet: `build` refuses `files` and `connect_unix`, since the tests that try to get around such a rule have not run there. The other rules are the same. Under a grant `giong::fs` opens nothing by its path there, so open the file outside, and give the work the `File`.

## Services inside your network

A name granted with `connect` does not lead into a private network, nor to loopback, link-local addresses or a metadata service. Whoever answers for it in DNS chooses the address, and could point it at a host inside: a weather plug-in has no business there. (It can lead to this machine's own public address, on the port of the rule.) A service of your own that is found by its name says so in the rule:

```rust,no_run
# fn main() -> std::io::Result<()> {
let grant = giong::grant::Grant::builder("job:report")
    // A name that you answer for, in DNS or in Kubernetes.
    .connect_private("db.internal:5432")
    .connect_private("*.svc.cluster.local:8080")
    // Or by address, one or a range.
    .connect("10.20.0.0/16:8443")
    .build()?;
# drop(grant);
# Ok(())
# }
```

A name can lead inside and outside at once (split DNS, a load balancer with two addresses). With `connect` the private address is left out and the others are tried; where none of those answers, the error is that of the network, and says nothing of the grant.

A Redis Cluster tells its nodes, and a Redis Sentinel the primary, by address. The rule for the name that you connect to does not give those: add a range for their network and port (`10.20.0.0/16:6379`), or have the servers announce host names and grant those with `connect_private`:

- **Cluster** (Redis 7 or later): `cluster-announce-hostname <name>` and `cluster-preferred-endpoint-type hostname` on every node.
- **Sentinel** (Redis 6.2 or later): `sentinel resolve-hostnames yes` and `sentinel announce-hostnames yes` on every sentinel, `sentinel monitor` with the primary's name in place of its address, and `replica-announce-ip <name>` on every server that can become the primary. Without the last one, the sentinels name the new primary by address after a failover, and the grant refuses it.

After a failover the work reaches the new primary only where a rule gives its address or its name, so list them all.

This machine (`127.0.0.1`), link-local addresses and the metadata services of clouds are given by neither: only by a rule for the one address, or by the host `localhost`. The lists are in the documentation of `giong::grant`.

`connect_private` takes names alone, and an address goes into `connect`. Where the host comes from your settings, and may be either:

```rust
use giong::grant::GrantBuilder;
use std::net::{IpAddr, SocketAddr};

/// `host` is one that you wrote: a name of yours, or an address.
fn connect_to(grant: GrantBuilder, host: &str, port: u16) -> GrantBuilder {
    match host.parse::<IpAddr>() {
        Ok(ip) => grant.connect(&SocketAddr::new(ip, port).to_string()),
        Err(_) => grant.connect_private(&format!("{host}:{port}")),
    }
}

fn main() -> std::io::Result<()> {
    for host in ["db.internal", "10.0.0.7", "fd00::7"] {
        connect_to(giong::grant::Grant::builder("job"), host, 5432).build()?;
    }
    Ok(())
}
```

## Rules in a file

The same rules as text, one a line, for a manifest that is reviewed without the program, or that comes with a plug-in:

```rust,no_run
# fn main() -> std::io::Result<()> {
use giong::grant::Grant;

let text = std::fs::read_to_string("/etc/service/weather.rules")?;
let grant = Grant::builder("plugin:weather").rules(&text).build()?;
# drop(grant);
# Ok(())
# }
```

```text
# weather plug-in
connect api.weather.example:443
connect_private cache.internal:6379
files "/srv/weather cache" read-write
run /usr/bin/convert
```

A line that giong does not understand is an error with its number and what to write ([GIONG-E0059](../errors/E0059.md)), never skipped. `Grant::rules` writes the text of a grant. The label, `.audit()` and secrets are not in it: whoever writes the file does not choose those. What a plug-in asks for in a manifest of its own is a wish: run it inside a grant that you wrote, which then holds as well. A rule that depends on the settings goes beside the text, with the method of its name: the text has no variables.

## Try it against a server on your machine

A granted name that leads to this machine is refused: that is the protection against a name that somebody points at your loopback. A test that has `api.weather.example` in `/etc/hosts` meets it too. Take the host from the settings, so that it is `localhost` in the test, for the URL and for the rule alike:

```rust
use giong::error::{code, Code};
use giong::grant::Grant;
use giong::net::{TcpListener, TcpStream};

fn main() -> std::io::Result<()> {
    giong::block_on(async {
        let server = TcpListener::bind("127.0.0.1:0")?;
        let port = server.local_addr()?.port();
        let grant = Grant::builder("test").connect(&format!("localhost:{port}")).build()?;
        let work = || async {
            TcpStream::connect(("localhost", port)).await?;
            // Another service of this machine, or whatever a tool was talked into.
            let e = TcpStream::connect("localhost:1").await.unwrap_err();
            assert_eq!(code(&e), Some(Code::GrantDenied));
            Ok(())
        };
        grant.scope(work).await
    })
}
```

## What to avoid

- **A rule for every host.** There is none: `connect("*:443")` and `connect("0.0.0.0/0:443")` are errors. A tool that fetches any address it is given cannot be described by a grant yet. Run it in a service of its own.
- **A rule for a server that many share.** `connect` says which host the work may connect to, and not which site it asks that host for: an HTTP request may name another one in its `Host` header, and a server that serves both answers. (A request with a secret is refused then.)
- **A rule from data.** A value from a request or a tenant in a rule can be a range, a wildcard, an absolute path that replaces the one it is joined to, or one more line of a text. Choose among rules that you wrote.
- **`connect_private` for a name that is not yours.** Whoever answers for it chooses the host inside.
- **A program that runs other programs.** The grant does not follow what it starts, and the work chooses its arguments: a shell or an interpreter is every program, and so is `git`, `make`, `npm`, `tar` or `find` with a directory to write to, from which they read settings. A script with a `#!` line runs the interpreter that the line names, which has no rule of its own. Give the work a function that starts it with fixed arguments instead. A path among the arguments is not checked: ask `grant::check(Effect::read(path))` and pass on that same path, or read the file with `giong::fs` and write it to the program's standard input (`Stdio::piped()`). If it needs the rule, name a program that no granted work can write to, nor to what it reads, by no other name of that file either: a hard link in a directory that the work may write to is the same file, and package managers make some between their cache and what they install. Nor may it lie in an overlay, a mounted image or a FUSE mount that is made of files in such a directory: `build` sees other mounts of the directory, and none of these. The command cannot set a variable to a new value under a grant (`LD_PRELOAD`, `BASH_ENV`, `GIT_SSH_COMMAND` and others run code): set it for the whole service, or start the program outside.
- **A read-only directory inside a read-write one.** Rules add up, and none takes away from another: the grant does not build. The same holds for a socket or a program inside a directory that the work may write to, as it could put another in its place, and also by another path of that directory, where it is mounted twice.
- **A directory that granted work can replace.** The rule holds for the directory that was there when the grant was built. One that is built later, by the same path, has what is there then. Name directories whose parents only the service can change.
- **A rule for `/etc` to read one file.** It gives everything beneath `/etc`. Open the file outside the grant, and hand it in.
- **A secret for a port without TLS.** The grant says where the secret goes, not who listens on the way.
- **A grant for passing on.** Work inherits the grants around it by itself. One of them, sent to work outside, is without the others. Send other work data, and let it run under a grant of its own.
- **An effect of your own that nobody asked about.** giong does not see `std::fs`, `std::net` or a C library. Ask `grant::check(Effect::read(path))`, `Effect::connect(addr)` or the like right before, on the task and not on a thread of your own, and pass on the same path, which has to be absolute, without `..` and without a link in it. A library does so in every build, and has no feature for it: without giong's `grants`, `check` allows everything and costs nothing. To connect to a name, look it up with `giong::net::lookup_host` and ask about the address you connect to: a name may lead to this machine.
- **Trying again after a refusal.** The same work under the same grant is refused again. `grant::is_refusal(&e)` finds the refusal in any error that passes on its source.
