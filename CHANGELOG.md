# Changelog

All notable changes to giong are recorded here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the
project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html). While the
version is `0.x`, a minor release (`0.1` → `0.2`) may contain breaking changes.

## [Unreleased]

## [1.6.46] - 2027-01-02

### Added

- **giong-postgres**: `Transaction::commit_with([(sql, params), ..])` runs the last statements
  of a transaction in order and commits, all in one round trip, and returns an `Answer` with
  the rows and the row count of each. If one fails, nothing of the transaction stays.

### Fixed

- **giong-postgres**: statements of a transaction awaited at once (with `join!`, say) run in
  the order they are written, also when the connection has to prepare one of them first.
  Until now those behind it that were prepared already went ahead of it, so a
  `SELECT ... FOR UPDATE` could take its lock after the next statement had read.

## [1.6.45] - 2026-12-31

### Added

- **giong**: `grant::check`, `grant::Effect` and `grant::is_refusal` are in every build, so that a
  library asks a capability grant before an effect of its own without a feature that somebody could
  forget. Without `grants` they allow everything and cost nothing. `is_refusal` finds the refusal of
  a grant in any error that passes on its source, whatever crate wrapped it.
- **docs**: [how to limit what a piece of work may do](docs/guides/grants.md): plug-ins, a grant for
  each request, durable workflows, finding the rules, and what to avoid.
- **giong** (`unstable-grants`): a refusal, `grant::Decision` (`rule`) and giong-mcp's `grants` tool
  have the rule that is missing, as a line that `GrantBuilder::rules` takes.
- **giong-grpc** (`unstable-grants` of giong): a call that a capability grant refuses fails with the
  status `INTERNAL`, whose `error_code()` is `GIONG-E0053`, and not with `UNAVAILABLE`, which asks for
  another try. `giong::grant::is_refusal` finds the refusal in the `Status`.
- **giong-durable** (`unstable-grants` of giong): `giong::grant::is_refusal` finds the refusal of a
  grant in the error of a journal. What a step or a workflow failed with is kept as text, and is no
  refusal for it, the first time as after a crash.
- **giong** (`unstable-grants`): `GrantBuilder` is `Debug`: its label and its rules, and of a secret the
  name.
- **giong** (`unstable-grants`): rules of a capability grant as text.
  `Grant::builder("plugin:weather").rules(&text)` reads a manifest with one rule a line
  (`connect api.weather.example:443`, `files "/srv/my docs" read-write`), several texts and rules in
  code add up, and `Grant::rules` writes the same text. A path with a space, a `#` or anything but
  visible ASCII in it is in quotes. What giong does not understand is an error with its line and
  never skipped, and so is a word more than 16 columns to the right of the one before it, which
  whoever reads the file may not see. A grant has at most 1024 rules.
- **giong** (`unstable-grants`): `GrantBuilder::connect_private`, for a name that may lead into a
  private network (`"db.internal:5432"`, `"*.svc.cluster.local:8080"`).
- **giong** (`unstable-grants`): the error `GIONG-E0059` (`Code::GrantInvalid`) for a rule that a
  grant does not take. It names the label, the line, the rule and one reason, and says what to
  write. A directory that is not there is one too. Both were `GIONG-E0004`.
- **giong** (`unstable-grants`): `Grant::secrets`, the names of a grant's secrets and where they may
  go. giong-mcp's `grants` tool has them in a field of their own.
- **giong**: capability grants are stable, behind the feature `grants` (off by default and compiled
  out). `Grant::builder("plugin:weather").connect("api.weather.example:443").build()?` says what a
  piece of work may reach, and `grant.scope(|| work()).await` runs it under that: hosts and
  addresses, ports to listen on, directories, Unix sockets and programs, and nothing else.
  docs/STABILITY.md has what is promised for the rest of 1.x, and docs/guides/grants.md how to use
  them. Secrets, the journal of refusals, the counts and the effect manifest of the process stay
  behind `unstable-grants`, which turns `grants` on. Take the companion crates of the same release or
  newer ones: an older one builds with this giong and does not ask the grant everywhere.

### Changed

- **giong** (`unstable-grants`): `Effect` is opaque and `check` takes it by value:
  `check(Effect::connect(addr))`, and so `connect_unix`, `listen`, `read`, `write` and `run`, which
  takes the `std::process::Command` as it will be started. A name is no effect any more: look it up
  with `giong::net::lookup_host` and ask about the address. The error of a refusal has a source.
- **giong-http**, **giong-mcp**, **giong-tls**: the checks of a capability grant are in every build.
  The client's requests, the address of the MCP server and the engines of the launch helper were
  checked only with the crate's own `unstable-grants`, which is for secrets alone now, and in
  giong-mcp for the `grants` tool.
- **giong** (`unstable-grants`): code outside a grant that awaits a task under it gets the
  message of its panic, not a payload of another type. Under a grant, a `..` in the path of
  `Builder::record` and of a file that a companion crate opens is taken by the path's text, as in
  `giong::fs`.
- **giong** (`unstable-grants`): under a grant, removing or renaming the granted directory
  itself is refused (it changes the directory it is in), and so is `fs::metadata` of a symbolic
  link; Unix sockets with an abstract address are refused.
- **giong** (`unstable-grants`): `GrantBuilder::run` takes the absolute path of a program that exists.
  A name was looked up in `PATH` when the program was started; the error has the path it leads to.
- **giong** (`unstable-grants`): a grant with a rule that says something else than it gives does not
  build: a read-only directory, a socket or a program beneath a read-write directory, and a file in the
  place of a directory. The error names all such lines and what to write instead.
- **giong** (`unstable-grants`): the lines that an audit grant writes to stderr are
  `{"giong":"grant-audit","grant":"..","rule":"..","for":".."}`, one for each rule that is missing, with
  the first effect that needed it, or `"rule":null` with `"why"` where there is none. They had the
  effect and its target alone. A path through a symbolic link beneath a granted directory has a line
  now. A connect to an address that the work looked up has none, as the rule for the name gives it.
  After 1024 lines one more says that there are others.
- **giong** (`unstable-grants`): `Access` has no order (`PartialOrd`, `Ord`).
- **giong-http**: an error after a redirect names the URL whose answer sent the request there
  (`cannot connect to http://10.0.0.7:80 (redirected there by https://shop.example/cart): ..`). One
  that a capability grant refused says so once, with one link, and no longer asks whether the
  server is up.
- **giong** (`unstable-grants`): on Windows `GrantBuilder::build` refuses `files` and `connect_unix`,
  until the tests that try to get around such a rule have passed there. Open the file outside the grant,
  and give the work the `File`.
- **giong-redis** (`unstable-grants` of giong): where grants alone keep a client from the sentinels, or
  from the primary they name, it says so at once. It asked again until the connect timeout was over.
- **giong** (`unstable-grants`): a name granted with `connect` does not lead into a private network
  (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10`, `fc00::/7`), in no form of such
  an address (NAT64, 6to4) and not through a redirect or as a proxy of giong-http's client: whoever
  answers for the name chooses the address. Write `connect_private` for a name of your own, which the
  refusal says.
- **giong** (`unstable-grants`): a range is given to `connect` (`"10.0.0.0/8:5432"`,
  `"[fd00::/8]:443"`), and `connect_net` is gone. A range that touches loopback, link-local, multicast
  or reserved addresses does not build, so there is no `0.0.0.0/0`, and one around a cloud's metadata
  service does not give that, in the kernel's filter of a sealed process either. These are reached by a
  rule for the one address.
- **giong** (`unstable-grants`): `GrantBuilder::unix` is `connect_unix`. `listen` takes port 0 for any
  free port, and no `*`. `Grant::rules` gives one text and no list, and `Grant::parse` is gone:
  `GrantBuilder::rules` reads it. The path of `files` and `connect_unix` is absolute, without `.`,
  `..`, an empty name or a slash at its end, so that `base.join("")` does not grant all of `base`.
  A label is not empty.
- **giong** (`unstable-grants`): the refusal of an effect says the missing rule as a line of the text.
  For link-local addresses and metadata services it says none.
- **giong** (`unstable-grants`): a learning run (`GIONG_EFFECTS_LEARN`) writes that text, with
  `connect_private` for a name that led into a private network. Paths that no line could say before are
  in it, in quotes.
- **giong-cli**: `giong sandbox check` reads the new text. Files with `unix` or `connect_net` lines are
  refused with the line and what it is now: make the learned file again.
- **giong** (`unstable-grants`): work comes under a capability grant with `Grant::scope`, which takes a
  function: `grant.scope(|| work()).await`. It calls the function at once and polls its future under
  the grant. `Scope::grant` is gone: it took a future, so that a task started where the future is
  made (`giong::spawn(..)` in the place of `work`) ran outside the grant, and nothing said so. For
  tasks that are to end with the work, run a `task::Scope` inside: `grant.scope(|| scope.run(..))`.
  A future that is awaited under other grants than those it was made under has to be allowed an
  effect by all of them.
- **giong** (`unstable-grants`): `grant::current` is gone. It gave one grant where several can be in
  force, and work that was run under that one was without the others. Keep the `Grant` you built for
  its counts and rules.
- **giong**: without `unstable-grants` a grant keeps no counts and no journal. The refusal itself
  (`GIONG-E0053`) and the lines of an audit grant are the same with both features.

### Fixed

- **giong-gateway**: where the system's ephemeral ports begin below 20001
  (`net.ipv4.ip_local_port_range = 1024 65535`, as on many busy servers, and in gVisor), the gateway
  had a single port for all engines with `{port}` in their command, and refused to be built with a
  second one: "no free port on 127.0.0.1 between 20000 and 20001". There are now at least a thousand,
  outside that range where it leaves as many.
- **giong**: on Linux an open under a capability grant, for a path with `..` in it, could fail with
  "Resource temporarily unavailable" (`EAGAIN`) while other programs on the machine renamed files all
  the time. The kernel asks for another try then, and giong gave up after 16. It tries 128 times now.
  `fs::Root` refuses a path with `..` and never had this fault.
- **giong-gateway** (`unstable-grants` of giong): a request that a capability grant keeps from an
  engine no longer counts as a failure of the engine: every caller of the model got `GIONG-E4402` for a
  second, and up to 30 as it went on. A request goes to the engines that it may ask, waits for them
  as if there were no others, and is refused where it may ask none. An engine that the gateway starts
  itself is started, watched and asked for its health under the grants that the gateway was made
  under, and is not started for a request that may not ask it. `giong::grant::is_refusal` finds the
  refusal in an `Error`, and a run of `Jobs` stops at one instead of giving jobs up; it puts none in
  a batch of a provider that it may not ask. The gateway's own clients are told that there was a
  refusal, and not what the grant allows.
- **giong-gateway**: a request whose engine failed goes to another one that is open again also where
  others wait in the queue, once these have theirs. It got the failure.
- **giong-http** (`client`, `unstable-grants` of giong): where a grant leaves a request only some of the
  addresses of a server that speaks HTTP/2, a connection being opened to those no longer holds up
  requests that may go to the others too, and ends with the last request that waits for it.
- **giong-web** (`unstable-grants` of giong): the exporter of `middleware::Otlp` sends under the grants
  that the middleware was made under. It sent under those of the first request on each worker, and
  every span of that worker was lost where these had no rule for the collector.
- **giong-quic** (`unstable-grants` of giong): `Endpoint::server` on port 0 needs the rule to listen,
  as a `TcpListener` does and as it did on every other port. Without one the server was made and
  answered nobody, and a grant in audit mode did not say that the rule was missing.
- **giong-postgres** (`unstable-grants`): with fallback hosts or a `target_session_attrs`, an error
  where a grant refused every host is a refusal: `is_refusal` finds it, `is_transient()` is `false`
  and a pool does not keep it for others.
- **giong-redis** (`sentinel`, `unstable-grants`): a primary that the grant refuses is that error, at
  once, where the sentinels name no other and all of them were heard. It was asked for again until the
  connect timeout, and the error then was that time was up. And one that is not to have the
  `password_secret` no longer ends the search while another sentinel names the right one.
- **giong-redis** (`sentinel`): the error of a search that ran out of time names a server that took
  the connection and did not answer. It said of the sentinel that named it "not asked yet".
- **giong-postgres**, **giong-mysql**, **giong-redis** (`unstable-grants`): the error of a refused
  connect has the code and the page once, and does not ask whether the server is running.
- **giong** (`unstable-grants`): work that starts itself again under its grant, over and over, does
  not make each check longer, nor end the process with a stack overflow after some ten thousand
  rounds. A grant that is in force already is not added again.
- **giong** (`unstable-grants`): a waker or a buffer of granted work that panics where giong calls
  or drops it ends nobody else's work.
- **giong** (`unstable-grants`): the addresses of granted names that a grant remembers are no longer
  forgotten all at once at the 1025th. One that a connection uses stays, also that of an idle
  HTTP/3 connection of giong-http's client, which ran into its timeout after some 2000 others.
- **giong** (`unstable-grants`): an audit grant no longer panics when stderr is closed. It logs a
  granted name that leads to a loopback or another special address, which the same grant refuses
  without `audit`.
- **giong-http** (`unstable-grants`): a request with `header_secret` works in a client that was
  used outside the grant before, also by a request that was taken from one scope to another. With
  `http3`, a client made under a grant that names its server works for others too, where it ran
  into its connect timeout.
- **giong-mysql** (`unstable-grants`): `CancelToken::cancel` works under a grant for the server's
  name, also with a `password_secret`. There and in **giong-postgres**, a cancel request goes out
  under the grants of the connection, as for the connections of a pool.
- **giong-redis** (`cluster`, `unstable-grants`): a command for a node that the grant refuses fails
  at once. The `Cluster` tried the node six times, waiting in between, and each try took a line of
  the journal. A command without a key goes to a node that the grant allows.
- **giong-quic**, **giong-http** (`unstable-grants`, `http3`): a QUIC or HTTP/3 server works under a
  grant with the rule to listen, as one over TCP does. What it sent to its clients was refused as a
  connect to them.
- **giong** (`unstable-grants`): each `GIONG-E0053` names the grant that refused, is counted, and
  is in the journal, also that of a Unix socket which giong cannot reach without `/proc`. What no
  rule can allow (an abstract Unix address, a `PATH` of the command's own, the seal) no longer
  comes with the advice to add a rule.
- **giong** (`unstable-grants`): whether a path with `..` is allowed no longer depends on the order
  of a grant's file rules.
- **giong** (`unstable-grants`): a Unix socket is bound and reached by a relative path also when
  the working directory's own path is too long for a socket's address. A path with two slashes
  after a granted directory is no longer refused, and `Builder::effects` covers opens beneath a
  `Root` by where the root is. An address that the work's own lookup returned is allowed as the
  host of a request too, not only for a connect.
- **giong** (`unstable-grants`): `UnixListener::bind` and `UnixDatagram::bind` at a path that ends in
  `.` or `..` fail, as they do without a grant. They made a socket in that directory, under the
  directory's own name, and told an address that it did not have.
- **giong** (`unstable-grants`): a grant with more than sixteen rules for one name, each with a
  port of its own, allows the connects to all of them, not the first sixteen.
- **giong** (`unstable-grants`): the rule that a `GIONG-E0053` advises is one that a grant can have:
  with `*` where the port is not known, brackets around an IPv6 address, and an absolute directory
  also for a relative path.
- **giong-http**, **giong-postgres**, **giong-mysql**, **giong-redis** (`unstable-grants`): an error
  behind which there is a refusal says so. `giong_code()` is `GIONG-E0053` (or `E0054`) and
  `is_transient()` is `false`, and giong-web answers it with `500`, not with a `503` that asks the
  client to come back.
- **giong-http** (`http3`, `unstable-grants`): a server that offers HTTP/3 on a port that the grant
  of a request does not allow is asked over TCP. Each request to it failed, or left a refusal in
  the journal.
- **giong-durable** (with giong's `unstable-grants`): a step that a grant refuses fails at once. It
  was tried five times, with the waits between them. And a journal in a file is rewritten under the
  grants it was opened under, not under those of the task whose entry made it long enough, which
  could not write there: the journal then grew on.
- **giong** (`unstable-grants`): `net::activated_sockets` called by work under a grant, where the
  service manager passed no socket, does not use up the one call that a service has.
- **giong-http**, **giong-postgres**: an error to which a hint or the place it came from was added could
  lose its source but for the text of it. It keeps the source itself, so `raw_os_error()` is there, and
  `giong::grant::is_refusal` finds a grant in it.
- **giong-http** (`http3`): a request that goes over HTTP/3 because the server offers it
  (`ClientBuilder::http3`) goes over TCP when its connection closes under it, or the server rejects
  it, and no new one can be opened. It failed with `GIONG-E1102` or `GIONG-E1103`, although the
  server answered over TCP: a server that stopped its HTTP/3 failed the requests that were on the
  way.

### Security

- **giong-quic** (`unstable-grants` of giong): the bytes given to `SendStream::write_chunk`, which
  the endpoint keeps until the peer has them, are dropped under the grant of the work that wrote
  them. The owner of such a `Bytes` ran its destructor in the endpoint's driver, with the rights
  of whoever made the endpoint; one that panicked there also ended the endpoint for everybody.
  And the code in a `ClientConfig` or a `ServerConfig` (with `unstable-rustls`: a certificate
  verifier or resolver, a session store, a crypto provider), which the driver calls for the
  handshake and for every packet, runs under the grants that the configuration was made under.
- **giong-quic** (`unstable-grants` of giong): `Endpoint::connect` and `connect_early` need the
  grant of the work that calls them for the address. With an endpoint made outside its grant, work
  could connect to any. Where the grants that the endpoint itself was made under have no rule for
  the address, they fail at once with that refusal; they waited for the idle timeout, 30 seconds.
- **giong-tls** (`unstable-grants`): the launch helper of a sealed giong-gateway refuses, as
  `giong::process::Command` does, an engine whose environment sets a variable to a new value, which
  can make a granted program run another. It needs the grant to listen on an engine's address too,
  which it takes for a moment to see that nobody else has it.

- **giong-mcp** (`unstable-grants`): a server started by work under a grant answers under that grant.
  It showed the grants, the rules and the refusals of all other work, and could turn on profiling for
  the whole service. Its tools `profile` and `slow_requests` answer with an error that says so.
- **giong** (`unstable-grants`): ways out of a capability grant are closed. Granted
  work could leave its grant through `Budget::spawn`; through a destructor, or a closure that
  never ran; through a child of a scope around it; through `Runtime::run` on a lane thread;
  through a symbolic link, with `fs::metadata`, `remove_file`, `create_dir`, `rename` and
  `UnixListener::bind`; through the destructor of a result nobody took, or of what a panic
  carries, also one in another destructor; through the port of an address rule, which did not
  count for a name that led to that address; through a waker of the work's own, called by a timer,
  the driver or a channel; through a `Root` opened by a relative path before a change of
  directory; through `..`, on epoll where a seccomp profile hides `openat2`; through a grant in
  audit mode of its own; through a `Resolver` with a hosts text or name servers of its own; and
  through the `PATH` or the working directory of a granted `Command`, in which its program was
  looked up. Every operation by path is now made beneath the granted directory's descriptor without
  following links, on Linux and macOS,
  and `giong::fs` checks grants on Windows, where it did not. `net::activated_sockets`,
  `Builder::record`, `replay` and `Recording::open`, and `GrantBuilder::files` under another grant
  need the grant for what they take or open. A grant built under another one, and a recording, are
  opened beneath the outer grant's directory; `UnixListener::bind` leaves no socket file outside
  when a directory on the way is replaced by a link meanwhile; and on Linux a link moved onto the
  path of a granted Unix socket is not followed. A granted name cannot lead to the metadata services
  of Alibaba Cloud and Azure, nor to those of Google Cloud, Oracle Cloud, Scaleway and Akamai Cloud over
  IPv6 or to the EKS Pod Identity Agent, nor to an address of `192.0.0.0/24` (that of Oracle Compute Classic
  is there), nor to a special address written inside an IPv6 one (NAT64, 6to4,
  IPv4-translated).
- **giong** (`unstable-grants`): more of them. A connect by name that was polled in one granted
  scope first and in another then could reach a loopback or metadata address that the name led to.
  A change of the working directory by another thread, between two looks at a relative path, let a
  connect go to a Unix socket that no rule names, and `fs::Root::new` give a root with the rights
  of another directory. `Builder::effects`, `Builder::sandbox` and `sandbox::seal`, called by
  granted work in a runtime of its own, could settle a weaker sandbox for the whole process: the
  first and the last are refused now, and the second is for that runtime's threads alone.
- **giong** (`unstable-grants`): where the working directory of the process has been removed, a
  relative path is refused by every grant around the work. A grant in audit mode inside another was
  the only one asked, and let it through.
- **giong** (`unstable-grants`): an `observe::Source` that work under a grant registered is asked,
  and dropped, under that grant. `observe::snapshot`, which giong-mcp calls on every worker, ran
  its code with the rights of the caller, whom a panic in it reached too.
- **giong** (`unstable-grants`): `observe::take_profile` and `take_requests` give work under a grant
  nothing, and its `Handle::set_profiling` and `set_request_tracing` change nothing. It could take
  what the workers gather from whoever watches the service, and turn that off.
- **giong** (`unstable-grants`): a function that work under a grant has run by the seal of the
  process (`sandbox::before_seal`, hidden, new in 1.6.39) runs under that grant. It ran with the
  rights of the service, before the sandbox was closed; one that panicked made the seal fail, and
  one that asked for another was waited for without an end.
- **giong** (`unstable-grants`): a directory that has two paths (a bind mount, a volume that is mounted
  twice, one that was renamed since) is one to a grant. Work with a grant for one of them could put a
  link on the way of a Unix socket that other work bound by the other, so that the socket was made
  outside every granted directory. On Linux it is made in the open directory now, always: its peers
  see an address like `/proc/thread-self/fd/7/app.sock`, and a datagram socket that expects answers has
  to be bound outside the grant (`UnixDatagram::send_to_addr` and `connect_addr` refuse such an address,
  which names a descriptor of the thread that bound it). A rule for a socket, a program or a read-only directory inside a
  read-write one is refused also where it is inside by another path, and for a program that is
  mounted as a single file from there.
- **giong** (`unstable-grants`): the effect manifest of one runtime gives no other runtime of the
  process more than that one's own sandbox does. On epoll, a runtime with `FileAccess::None` could
  open whatever the manifest allows, by giong's own functions.
- **giong** (`unstable-grants`): `sandbox::seal()` in a runtime whose sandbox allows less than that of
  the first one with the effect manifest leaves the process what its own allows. Outside the
  manifest's directories Landlock and seccomp kept to the sandbox of the first one, so a
  `FileAccess::None` service that sealed itself could still read every file.
- **giong** (`unstable-grants`): `sandbox::seal()` by a runtime without the effect manifest lets the
  process open what the manifest of another one allows, on kernels where Landlock keeps files. The
  seccomp filter was that of the sealing runtime alone, so the files of the manifest were refused.
- **giong** (`unstable-grants`): before the seal, `fs::rename` asks the effect manifest of
  `Builder::effects` about both ends. It asked about the source alone, so that a file outside the
  manifest's directories could be replaced.
- **giong** (`unstable-grants`): the journal is one to rely on. A refusal by the kernel (a link
  planted in a granted directory that leads out of it) is counted and written down like any other,
  and no longer counted as allowed; so are an address left out because a name must not lead there,
  and, in the counts, a secret refused. Work under a grant cannot write entries under the label of
  another grant (the label of one it builds says where: `service/tenant:42/its own`), use up the
  lines that others' audits may write to stderr, write more than 1024 of them itself, or read the
  refusals of other work by running under a grant that both are under.
- **giong** (`unstable-grants`): `GrantStats::refused` counts every refusal of work under the grant,
  also by another grant in force. Work that ran under a grant of its own, which refused it as often
  as it liked and was gone afterwards, showed none on the grant it was given.
- **giong** (`unstable-grants`): work under a grant is not told what exists outside it, or where
  a link leads: a refusal and its journal entry name a path as it was given, in the same words
  whatever is there. It sees only its own part of the journal of refusals and the grants it runs
  under (`grant::recent_decisions`, `grant::live`), and `grant::decisions` takes nothing out of
  the journal while a grant is in force.
- **giong-http** (`unstable-grants`): the client checks the grant for every request, also one
  that goes out on a connection it kept, and for each hop of a redirect. Through a proxy it
  checks the host of the request as well as the proxy, which used to be all: **a grant that
  allows only the proxy no longer allows what is behind it**. A kept connection that leads to a
  loopback or another special address is not used for a granted name, nor is one over HTTP/3 to a
  port that is not granted; the request opens one of its own, to an address that is. A secret header does not go out with a second `Host` header that names
  another host, nor through a proxy: one bound to the host the proxy runs on went to the proxy, or
  through a tunnel to another port of that host.
- **giong-http** (`unstable-grants`, `websocket`): what `websocket::upgrade` runs on the connection
  keeps the grants of the handler that called it.
- **giong-tls**, **giong-postgres**, **giong-mysql**, **giong-redis**, **giong-mcp**
  (`unstable-grants`): a key file for `Certificates::from_pem_isolated`, a file named in a
  database URL, and the address of the MCP server need the grant of the code that names them.
  The file read, and the directory a socket file is made in, are the ones that were checked,
  whatever takes their place meanwhile.
- **giong-mcp** (Unix): the mode `0600` that the server gives its socket goes to that file alone. Work
  that may write in the directory could put a link in its place in time, and then the file that the
  link leads to got the mode.
- **giong-postgres**, **giong-mysql**, **giong-redis** (`unstable-grants`): a pool (and a Redis
  `Cluster`) opens its connections under the grants it was made under, not under those of the
  task that needs one. A pool handed to granted code works there, and a refusal is no longer
  given to other tasks that use the pool.
- **giong-http** (`unstable-grants`, `http3`): what a grant refuses one request over HTTP/3 is
  not given to other requests to that host, nor is a failure to connect where the grant leaves
  out an address of it, which kept the others from HTTP/3 for five minutes. The client's QUIC
  endpoint works under the grants the client was made under, not under those of the first request.
- **giong-compat** (`unstable-grants` of giong): the waker of granted work that a `Compat` stream
  keeps is called and dropped under the grant.
- **giong** (`unstable-grants`): a target of any length does not stay in the journal. Of one longer
  than 1 KiB, or of such a label, it keeps the first KiB and the length: a thousand refused hosts
  of a megabyte each were a gigabyte.
- **giong** (`unstable-grants`): an IPv6 range holds no IPv4 address. One written as
  `::ffff:127.0.0.1` was in `::/0`, in giong's check and in the filter of a sealed process.
- **giong** (`unstable-grants`): before the seal, a Unix socket is bound only where the effect
  manifest of `Builder::effects` lets the service write.
- **giong** (`unstable-grants`): a learning run (`GIONG_EFFECTS_LEARN`) writes no line of a manifest
  that somebody else chose. The path of a request with a line break in it added rules of its own.
  What no line can say is left out, and stderr has a word about it.
- **giong** (`unstable-grants`): what a grant refuses that several pieces of work share is in the
  journal with the labels of the grants around it, and says so whose work it was.
- **giong-http** (`acme`, `unstable-grants`): `Acme::start` needs the grant to write in the state
  directory, which it then reads and writes under the grants it was started under. Work under any
  grant could have it make directories and files anywhere, and serve the certificate, with its key,
  of another service.
- **giong-durable** (with giong's `unstable-grants`): `FileJournal::open` needs the grant for the
  file.
- **giong-postgres** (`unstable-grants`): the connection that giong-durable renews its lease on
  while the pool is full is opened under the grants of the pool, not those of the caller.
- **giong-quic** (`unstable-grants` of giong): datagrams that carry an address nobody has, sent to
  a server under a grant, no longer make it forget where its clients are, which it then could not
  answer.
- **giong** (`unstable-grants`): a command under a capability grant cannot set a variable to a new
  value. It could set `LD_PRELOAD`, `BASH_ENV`, `GIT_SSH_COMMAND` or the like, and a rule for one
  program was one for every program. It may leave variables out.
- **giong** (`unstable-grants`): `GrantBuilder::files` refuses `/`, `/proc`, `/sys`, `/dev` (but
  `/dev/shm`) and a directory on a file system of the kernel, or with one mounted in it (proc, sysfs,
  cgroups, the devices), whose files give the memory and the environment of the process, the disks and
  the settings of the machine; `GrantBuilder::run` a program, and `connect_unix` a socket, that the same
  grant lets the work replace.
- **giong** (`unstable-grants`): `GrantBuilder::run` refuses a path that leads through `/proc`, `/sys` or
  `/dev`, links followed. A rule for `/proc/self/fd/7` was one for every program that the work could
  open. Name the program itself: for the one that is running, what `std::env::current_exe()` gives.
- **giong** (`unstable-grants`): no path under a grant goes through a symbolic link, the path of a rule
  neither. `files` and `connect_unix` followed the links that were there when the grant was built,
  which work under another grant could have left. The error says where the link leads.
- **giong** (`unstable-grants`): `grant::check` says `Ok` for a path only where the system goes to the
  granted file: the path is absolute, without `..`, and no part of it is a symbolic link, and the
  directory is still the one that the grant was built for. It compared the path as text. To change the
  granted directory itself is refused, so a caller that removes `root.join(name)` does not lose `root`
  by an empty name.
- **giong** (`unstable-grants`): two grants in force with a rule for one path allow nothing there when
  another directory took its place after the first of them was built. The work went on in the directory
  of one of them, which the other had never held.
- **giong** (`unstable-grants`): a refusal is one line in which every character can be seen, and of a
  long target or of many rules it has the start. A path or a host name with a line break or an escape
  character in it, which somebody sent, wrote lines of its own to the log and the terminal. A name with
  a space in it is in double quotes, so that it does not read as the advice of the refusal.
- **giong** (`unstable-grants`): a file is not created with the set-user-ID or set-group-ID bit under
  a grant.

## [1.6.44] - 2026-12-30

### Changed

- **giong-quic**: giong's own QUIC engine is the default, for giong-http's HTTP/3 too. The one
  before, quinn-proto, is still built: `GIONG_QUIC_ENGINE=quinn` in the environment of a process
  runs its endpoints on it. The API is the same on both, and so are the errors but for a few corner
  cases ([list](giong-quic/DESIGN.md#6-the-native-engine-against-quinn-proto-december-2026)): a
  stream both sides gave up, for one, says `GIONG-E3604` where it said `GIONG-E3603`. Clients that
  speak only a draft of QUIC (29 to 34) are no longer served: they are told to speak version 1.
  A silent HTTP/3 connection is put away, as those of HTTP/2 are (`Server::park_idle_after`), and
  takes 3.1 KB instead of 32; the first request after 12 s of silence costs about a third more CPU
  for it. Between two machines, on one core, the new default answers 12% more small requests, 48%
  more on 256 connections, takes 15% more new connections and moves 12% more in bulk. Where many
  packets are lost it is slower with large transfers. In a simulator one of 1 MiB to a client on
  quinn-proto takes up to 11% longer at 5% loss, 1.09 to 1.63 times as long at 10% and 1.27 to 2.70
  times at 20%, the most on short paths; at 1% it takes 4 to 10% less. With giong at both ends it is
  level at 5% and takes up to 1.15 times as long at 10% and up to 2.00 times at 20%. Between the two
  machines, at 10%, 16 downloads at a time were 2 to 7% slower
  ([measured](docs/BENCHMARKS.md#the-native-engine)). An HTTP/3 program grows by 0.6 MB with both
  engines in it. The `unstable-native-quic` feature does nothing any more.
- **giong-tls**, **giong-quic**: rustls 0.23.49 is the oldest version they take (0.23.47 before). Its
  servers rank the key exchange groups themselves, secp384r1 ahead of X25519, which costs a client
  without a post-quantum group (OpenSSL before 3.5, Java) one more round trip. Servers made from
  certificates still go by the client's order, on both QUIC engines too, and clients still send the
  shares of X25519MLKEM768 and X25519. A configuration given to `from_rustls` or `new`
  (`unstable-rustls`) does as rustls does.
- **giong-quic**: `ClientConfig::new` (`unstable-rustls`) refuses cipher suites without
  `TLS13_AES_128_GCM_SHA256`, as `ServerConfig::new` does: since 0.23.49 rustls refuses such a client
  too, one that offers ChaCha20 alone for example.

### Fixed

- **giong-cli**: the first build of `giong dev` on Windows could fail with "failed to create
  directory `target`: Access is denied". Cargo makes that directory under another name and
  renames it, which Windows refuses while a program has a file in it open, such as a virus
  scanner, or `giong dev` itself as it looks for changes. `giong dev` makes the directory before
  cargo runs, with what cargo puts into it.
- **giong-cli**: a browser that `giong dev` opens (the key `o`) in the moment it starts a build or
  the service no longer gets their pipes or the listening sockets, which it would hold open for as
  long as it runs ([#1371](https://github.com/giong-run/Giong/issues/1371)).
- **giong**: a worker that went to sleep right after a write or read was dropped could keep its buffer
  until something woke the worker again: with epoll and on macOS always, with io_uring and on Windows
  when the kernel was done with the operation before it was dropped. A server without further traffic
  kept the answers of the last clients it had given up, however large. They are freed before the
  worker sleeps.
- **giong-quic**: on a path that loses many packets a connection of giong's own engine could be silent
  for up to half a minute, and end with `GIONG-E3603` (timed out). Where the first acknowledgement was
  lost, the one that came a second later was taken for the round trip of the path, so that the probe
  timeout began at three seconds and doubled; and an acknowledgement that was lost later was not sent
  again with a probe. A sample across a timeout now counts only until there is a better one, without
  the time for which the peer held the acknowledgement, which giong now also says for the packets of
  the handshake. No release had this engine as its default.
- **giong**: with io_uring, a vectored write to a socket whose send buffer has a fixed size
  (`SO_SNDBUF`) took a whole CPU while the system was at its limit for TCP memory, if the stream had
  been used with `send_file` or `splice_to` before, or was made from a non-blocking socket of the
  standard library. It now tries again after 1 to 32 ms.
- **giong-http**: over HTTP/1.1, `Server::write_timeout` did not end a connection whose client read
  nothing while the system was at its limit for TCP memory: each try to send counted as progress.
  Where the kernel says how much the client has taken, only that counts now.
- **giong-http**: `Server::write_timeout` could end a connection over Multipath TCP (a listener handed
  over to giong) whose client had gone on over another network path and still read, over HTTP/2.
- **giong-quic**: a short answer beside downloads that fill the interface waits less, on both engines.
  Since 1.6.42 one worker's socket that was found empty once had the sockets of all workers hold twice
  as much, though the interface was never idle, and the answer waited behind the batch that waits for
  room. Now it goes into the full socket at once. On two machines with a 25 Gbit/s link, 4 and 8
  workers beside 24 downloads: 1.9 to 5.0 times as many short answers, and a 99th percentile of 19 to
  52% of what it was; the downloads get 0.4 to 0.8% less
  ([measured](https://github.com/giong-run/Giong/tree/main/bench/results/quic/two-machines-2026-12)).

### Security

- **giong**: with io_uring, a send to a peer that had closed its sending side (as `nc -N` does) and
  did not read waited in a thread of the kernel's, one for each such connection, up to Linux 7.3.4.
  These threads count among those of the process: a server with 40 such clients had 44 threads until
  `Server::write_timeout` ended the connections. With more of them than its limit on threads
  (`pids.max`) allowed, it could start none of its own. A send that finds no room now comes back from
  the kernel and waits as other operations do, whatever the peer has closed; as with epoll, it then
  goes on only while its future is polled. With epoll, and on macOS and Windows, there was no such
  fault.

## [1.6.43] - 2026-12-29

### Added

- **giong-quic**: the native engine (`unstable-native-quic`) writes `tracing` events, as quinn-proto
  does: a connection that is there, moves to another address or ends, with the reason, and the
  clients the server turns away at `debug`; lost packets, probes and packets that do not open at
  `trace`. Where nobody listens they cost nothing that shows.

### Changed

- **giong-quic**: an endpoint asks for a receive buffer of 2 MiB (Linux counts it as 4, and gives at
  most twice `net.core.rmem_max`); a larger default set on the machine is kept. With 256 busy
  connections on one worker the kernel dropped datagrams, and requests waited for a timeout. On two
  machines with a 25 Gbit/s link, 1 KiB answers: 320k to 390k requests/s, p99 80 to 3.9 ms, no drops
  (native engine 432k to 583k, p99 55 to 2.7 ms); uploads 13% and 31% faster. The median grows, 0.7
  to 2.5 ms and 0.5 to 1.6 ms: requests wait in the buffer in place of being dropped
  ([measured](https://github.com/giong-run/Giong/tree/main/bench/results/quic/two-machines-2026-12)).
- **giong-quic**: the native engine paces a fast path in batches of up to a millisecond, not
  datagram by datagram: 42% less CPU for each byte over 100 ms at 3 Gbit/s.
- **giong-tls**, **giong-quic**: rustls 0.23.47 is the oldest version they take (0.23.46 before). Up
  to 0.23.46 a server that takes early data over TCP let a handshake message begin under the keys of
  the early data and end under the next ones; only a configuration given to `new` with the
  `unstable-rustls` feature can take early data there.
- **giong-quic**: `ServerConfig::new` (`unstable-rustls`) says what is missing when the cipher suites
  are without `TLS13_AES_128_GCM_SHA256`. Since 0.23.47 rustls refuses such a server, one that offers
  ChaCha20 alone for example. A client may still do so.

### Fixed

- **giong**: with io_uring, `send_file` and `splice_to` took a whole CPU while the system was at its
  limit for TCP memory, on a socket whose send buffer has a fixed size (`SO_SNDBUF`). They now try
  again after 1 to 32 ms.
- **giong**: messages that a `UnixDatagram` sends while its receiver's queue is full are no longer
  lost. With io_uring, the driver that Gióng picks by itself from Linux 6.0 on, a message that had
  to wait for room arrived **empty**, and its send returned `Ok(0)`: Linux takes the bytes out of a
  message before it looks at the queue, and the ring then sent what was left. This concerns
  `send_to`, `send_to_addr`, `send_with_fds` and `send_to_with_fds` on all of these kernels, and
  `send` from Linux 6.10 on, in all releases since 1.5.0. (On Linux 6.0 the two that pass
  descriptors failed with "Bad address" instead, and nothing arrived.) Streams, UDP and the epoll
  driver lost nothing. A program that saw `Ok(0)` from such a send, or empty messages at the
  receiver, met this.
- **giong**: with epoll, a `send_to`, `send_to_addr` or `send_to_with_fds` on a `UnixDatagram` that
  waited for room took a whole CPU until there was some.
- **giong**: a `UnixDatagram` that sends to several receivers no longer waits for one that is stuck
  before it sends to another one, and a send that waits ends when its socket is shut down.
- **giong**: with epoll, a `send_file` or `splice_to` that found no room could miss the news of room
  and wait for ever, if its task had used up its share of the turn just then.
- **giong-redis**: a `Pool` with sentinels follows a failover that the sentinel it listened to
  says nothing of. It listened to one sentinel at a time, and one that is frozen, or in Redis'
  TILT mode (30 s without doing anything, after a slow disk held it up for some seconds), keeps
  its connections open and announces no failover: the pool went on writing to the old primary,
  and those writes were lost, while the other sentinels had announced the new one. It now
  listens to all of them, on one connection each, and where they differ believes the one with
  the newest configuration
  ([#1334](https://github.com/giong-run/Giong/issues/1334)).
- **giong-cli**: the calls that the build sandbox refused (`GIONG-E5089`) stand under each other.
  From the second one on they were indented by two more spaces than the first.

### Security

- **giong**, **giong-http**: with io_uring, a client that asked for a file larger than the sockets
  hold, closed its sending side (as `nc -N` does) and did not read took a whole CPU of the server,
  and `Server::write_timeout` never ended it: not one byte moved, but each of the server's tries
  counted as progress. Up to Linux 7.3.4 the kernel reports the closed side to whoever waits for
  room, at once and each time, and Gióng tried again without a pause. It now waits until there is
  room: eight such clients cost 2 ms of CPU time in two seconds, and are given up at the timeout.
  Affected, where the driver is io_uring (the default from Linux 6.0 on): file bodies over HTTP/1.1,
  and over HTTPS with kernel TLS; a large answer from memory behind a file on the same connection;
  `TcpStream::send_file` (since 0.5.0) and `splice_to` (since 1.6.2); and vectored writes to a
  stream that was used with one of the two before, or made from a non-blocking socket of the
  standard library. With epoll, and on macOS and Windows, there was no such fault.

## [1.6.42] - 2026-12-29

### Added

- **giong-web**: `files::Dir` serves a directory of static files, and `files::send` answers with
  one file. Broken downloads go on and videos can be sought in (`Range`, `If-Range`), a browser's
  copy that still holds is not sent again (`ETag`, `Last-Modified`, `304`), and a single-page
  application's addresses get its `index.html` (`Dir::fallback`). `..`, symbolic links and names
  that start with a `.` are never served.
- Error codes `GIONG-E1222` (no such file), `GIONG-E1223` (range past the end) and `GIONG-E1224`
  (the file has changed).

### Changed

- **giong**, **giong-cli**: `giong dev` calls a build ready, and `giong dev wait` returns, some
  160 ms sooner after every save: 82 ms after cargo is done instead of 243 (web template, medians
  on Linux). giong tells `giong dev` when each listener is first asked for connections, so it need
  not look on for 200 ms to see whether the build stays up. Debug builds and the `dev` feature
  only, as the rest of the hand-over. With an older giong, or a listener nobody accepts on, it
  still looks on.
- **giong-cli**: `giong dev` waits, for 2 s at most, while git writes the files. A rebase of ten
  commits is one build instead of up to seven.
- **giong-cli**: `giong dev` looks only at the file a save was told of, not at every file of its
  package: in a project of 20,000 files a save starts its build after 30 ms instead of 200.
- **giong-quic**, **giong-http**: a silent HTTP/3 connection of a server on giong-quic's own
  engine (`unstable-native-quic`) takes 3.5 KB instead of 13.7. The engine packs a server
  connection that nobody has used for one to two seconds into some hundred bytes until its next
  datagram, call or timer; one that needs more than 8 KB for that, mostly one with many open
  streams, stays as it is. Connections of `Server::serve_h3` also park, as HTTP/1.1 and HTTP/2
  ones do: a second (`Server::park_idle_after`) after its last request a connection ends its
  tasks and gives up the handles of its streams, and the client's next request or a shutdown
  brings it back. A request after 12 s of silence costs the server about a third more CPU (260
  instead of 196 µs), one every 3 s 7% more (120 instead of 112 µs); busy connections are level.
  A server with `Server::qpack_table_size` does not park its connections, and the default engine
  does neither.

### Fixed

- **giong-cli**: `giong dev` is found again when its `.giong` was deleted while it runs, as `git
  clean -fdx` does. `giong dev status` and `stop` said that nothing runs, and a second `giong dev`
  was refused the port by a service that nothing could name any more, or served a git worktree
  twice. The next command of the project now has the runner write `.giong` again, with the
  database container and the password that `giong db up` recorded there, so that `giong dev stop`
  stops the container and the next `giong dev` starts it. `giong dev status --all` lists the runner
  too. When `target` was deleted together with `.env`, `giong dev` builds instead of failing with
  `GIONG-E5017`, and `GIONG-E5019` names `giong dev restart` for a service whose giong-mcp socket
  was deleted.
- **giong-cli**: `giong dev stop` says so when the database container was removed by hand, and
  forgets it. It said that the container was stopped and its data kept.
- **giong-cli**: a member of a workspace that does not lie below its root (`package.workspace` in
  its `Cargo.toml`) finds the `giong dev` of the workspace. `giong routes`, `top` and `record` said
  that nothing runs, and `giong db` did not have the service started again.
- **giong-cli**: a `giong dev` that waits for a save asks the system one question 40 times a
  second, not five, to learn whether another command wants something of it: 0.12 s of CPU per
  minute on Linux, not 0.15. `giong dev stop` ends that wait at once, instead of being seen up to
  250 ms later.
- **giong-cli**: `giong dev --once` could end before it had shown the last lines of a program that
  writes a lot and ends: they are read first now, and are in `.giong/dev.log` too.
- **giong-cli**: `giong dev` no longer waits for all of `--ready-timeout` (30 s) on a build that
  hangs before it serves: a save that mends it is built after a second (after 2, 4, ... seconds
  when several in a row hang), and `giong dev stop` ends such a start, or any build, at once
  instead of after 30 or 5 seconds.
- **giong-cli**: `giong dev stop` during the first build of a project, or one of its dependencies,
  ends cargo and what it started too. They went on, and a build script that did not come to an end
  kept cargo's lock, so that the next `giong dev` waited without end.
- **giong-cli**: when the project comes to name a toolchain that is not installed while `giong dev`
  runs (`rust-toolchain.toml`, after a `git switch` for example), `giong dev` says that rustup
  installs it, and `giong dev stop` and the key `q` end that too. A save does not: it left a part of
  the toolchain, with which nothing builds. An error about such a part now says what to run, and an
  install that failed (no network) is no longer told as a mistake in the code.
- **giong-cli**: what `giong dev --background` builds no longer waits for good for a password that
  git asks for where nobody can answer: git says that it cannot ask, and the build fails with that
  and what to do. What `--warm` builds ahead waited too, with cargo's locks, and ends there now.
- **giong-cli**: what git and ssh say of a fetch that fails (`Authentication failed`,
  `Repository not found`) is shown, before git asks again and with the error of cargo. For want of a
  password or a key `giong dev` says what to do about that, where it said to fix the code.
- **giong-cli**: a build that fails names its error where cargo first showed the mistake in a
  `Cargo.toml` of a git dependency that nobody needs, one of a test for example. Cargo goes on
  without that one, and `giong dev`, `giong fix` and others named it as the cause.
- **giong-cli**: `giong test` names the compile error when cargo is told to write in colour
  (`CARGO_TERM_COLOR=always`, as CI sets it). It said `cargo test failed without a test failing`.
- **giong-cli**: a build that has to ask for something while the shell has `giong dev` in the
  background (`bg`, `&`) waits for `fg`. The kernel stopped all of `giong dev` for it, and with it
  the service. A save that takes the question out of a build script needs no answer any more.
- **giong-cli**: `giong dev` and `giong cache fill` no longer raise every dependency to its newest
  version in a project whose lock cargo keeps elsewhere (`resolver.lockfile-path`): they found no
  `Cargo.lock` at the root, and had cargo write one.
- **giong-cli**: a mistake in a macro that makes tens of thousands of compiler errors no longer
  keeps `giong check` and `giong dev` busy: 150,000 errors were read in 39 s and are in 2.3.
- **giong-cli**: `giong dev` started right after Ctrl-C was at times refused its port
  (GIONG-E5014): the kernel lets go of an io_uring socket some milliseconds after its process
  is gone. It waits for that now.
- **giong-cli**: after `giong dev stop`, a program that the service had started before it bound
  its address (a CSS or bundler watcher) no longer keeps the port open on Linux.
- **giong-cli**: a line of many megabytes in the service's output goes to `.giong/dev.log` only.
  The runner kept up to 400 such lines in memory, and `.giong/dev.json` got all of one when
  the service then ended.
- **giong-cli**: `giong dev` watches every file the build read, wherever it is: what `include_str!`
  or a build script's `rerun-if-changed` names outside the project, code behind a symbolic link, a
  `.env` that is one, and a file that git ignores but the binary has in it, such as a front end's
  `dist`. A save there was not seen, and `giong dev wait` said that the files as they are now serve.
- **giong-cli**: `giong dev` no longer builds without end when a build script writes code into
  `src/` or makes a front end that differs each time, or starts the service again without end when
  it writes a file in the project as it starts or ends, files with a new name each time included.
  After four builds or starts in a row for such a file, up to eight when the service writes it only
  as it ends or right after its start, it is left out when it is written then, and only then.
  `own_files` in `giong dev status --json` names it. For a file that the service writes later than
  that, and is started again for each time, a note says to list it in `.gitignore`. A file that the
  build reads, a `Cargo.toml`, a `Cargo.lock` and a `.env` are left out only when a build script
  writes them.
- **giong-cli**: `giong dev` sees the saves in a project whose own `.gitignore` ignores all of it
  (`*`), as one has it that is to stay out of every repository. It saw none. What else that file
  names is left out as before.
- **giong-cli**: a `.env` that is replaced by a link while `giong dev` runs is read at once, and a
  save of the file behind it is seen.
- **giong-cli**: `giong dev` skips what every `.gitignore` of the repository names, not only the one
  at the top of the project: each file a front end's dev server wrote restarted the service. It also
  skips Vim's other swap files, Emacs' auto-save files, Kate's swap files and `.DS_Store`.
- **giong-cli**: on Linux, a save in a directory put in the place of one that was moved away is seen
  at once, not up to 2 s later, and does not end the use of file events.
- **giong-cli**: on macOS, a save in the last milliseconds of a build is noticed also when cargo has
  written `Cargo.lock` just then. The build without it was started, and then the next one.
- **giong-cli**: a save made while the first build of `giong dev` still ran was built together with
  the `Cargo.lock` that build wrote, and so was not given up when another save followed.
- **giong-cli**: a variable of `.env` with a comment and no value (`KEY= # to fill in`) is empty. The
  comment was its value.
- **giong-cli**: the page of `GIONG-E5020` named a flag that `giong dev` does not have.
- **giong-cli**: the skill that `giong new` and `giong ai init` write says what `giong fix` does in
  the build sandbox: with macros of other crates in the build it shows what the compiler and clippy
  suggest and does not apply it (`GIONG-E5082`).
- The guide for code that comes from Tokio said that giong never makes a ready `.await` yield. It
  does: a task has a budget of 128 operations that finish at once for each poll, and the guide now
  says which operations count.
- **giong-cli**: `giong fix -- -m api/Cargo.toml` formats that package only, as with
  `--manifest-path`, of which newer cargos know `-m` as the short form: it formatted the whole
  workspace. So does `giong fix -- -qp api`, and `giong check` looks at the same packages.
- **giong-quic**, **giong-http**: a request in early data goes out with the datagram that opens its
  connection also when another task opened that one, as giong-http's client has it done since 1.6.41
  (`http3_prior_knowledge` with `ClientConfig::early_data`). It took a datagram of its own behind it,
  though there is room. The first response over a resumed connection is there up to 7% sooner.
- **giong**: `fs::read_dir` lets other tasks run between any two batches of entries, as documented,
  also when it reads them on the blocking lane (a network filesystem, or a directory of which one
  batch took a millisecond). When each batch was there at once, the listing held the worker until
  its end: 32 to 37 ms for 100,000 entries, now 0.2 ms at a time
  ([#1335](https://github.com/giong-run/Giong/issues/1335)).
- **giong-http** (`http3`): a server that shuts down lets the client hear which of its requests were
  refused. On a connection without a request in progress the GOAWAY that says so was dropped unsent,
  because the connection was closed at once: the client could not know whether a request it had just
  sent was handled, and may send it again only if it was not. The server closes ten round trips and
  50 ms later now (1 s at most), or as soon as the client does, and refuses what still arrives until
  then with `H3_REQUEST_REJECTED`. The runtime's `shutdown_grace` has to leave room for that.
- **giong-quic** (`unstable-rustls`): a panic in the application's part of a rustls configuration
  (what chooses the certificate, checks the peer's or says whether a client is asked for one, logs
  secrets or keeps sessions) ends the one connection, with the alert `internal_error`. It ended the
  task that drives the endpoint, and every other connection of it stood still. The error
  (`GIONG-E3602`, `GIONG-E3603`) says on which side the code panicked, and that this is the fault to
  fix.
- **giong-quic**: when the task that drives an endpoint ends with a panic, the connections of the
  endpoint are lost, with an error for whoever waits on one (`GIONG-E3603`, `GIONG-E3602` from
  `connect`), and the endpoint goes on: another task drives it on the same socket after a pause of
  50 ms, and `accept` and `connect` work as before. The peers are not told: one that only waits for
  an answer learns of it when its idle timeout is over. Until now everybody on this side waited for
  good: a server no longer answered on that worker, nor could a client of giong-http send another
  request over HTTP/3.
- **giong-quic**: a waker that the application wrote itself and that panics, or something of the
  application's that panics as it is dropped with its connection, no longer ends the task that
  drives the endpoint. (Two such panics in one drop, as of two owners of bytes in one stream, still
  end the process: Rust aborts it.)
- **giong-tls**, **giong-quic**: with rustls 0.23.49, which new builds have taken since 11 December,
  the first message of a TLS client to a server it does not know yet was 3,095 bytes instead of
  1,462 and had no X25519 key share, so that a server without post-quantum key exchange (OpenSSL
  before 3.5, for one) answered only in a second round trip; and SecP384r1MLKEM1024 was not
  recognized in what a peer sent. The key shares are those of rustls 0.23.46 again, and X25519 is
  named before P-384, which rustls 0.23.48 had turned around. Not changed here: a server with rustls
  0.23.49 takes P-384 from a client that offers it beside X25519 and has no post-quantum group, and
  such a client needs a second round trip.

## [1.6.41] - 2026-12-28

This release is about waits that never end. Three things to look at first. A request, a name lookup
or a database command whose future you keep and no longer poll, for example after a `select!` that
went on with something else, stopped every other one that waited for the same connection, name or
pool, until their time was up. A first attempt that failed could decide for the whole life of a
process: one HTTPS request made while no file descriptor was free, and every later one of that
client failed too. And a server on HTTP/3 that sends faster than its network interface takes the
data had later datagrams pass earlier ones and took that for loss: beside 20 downloads a request of
100 bytes waited up to 1.8 seconds, and now 0.04.

What changes for you: connections, name lookups and reconnects that others wait for run in a task of
their own, so the first request to such a server needs more than one poll before its first byte goes
out. `Client::websocket` with a `ws://` URL goes through an HTTP proxy with `CONNECT`, which the
proxy has to allow. `GIONG_QUIC_ENGINE` with a value this build has no engine for is an error
(`GIONG-E3601`). A client on HTTP/2 that never finishes its uploads can have a server hold 2.2 MiB
per connection instead of 1.7, and a worker keeps up to 32 MiB of buffers while large uploads go on.

Uploads are faster. On Linux with io_uring and one server CPU, bodies of 900 KB go from 4,391 to
13,913 a second over HTTP/1.1, and with 50 ms of round trip an upload of 16 MiB over HTTP/2 takes
0.9 seconds instead of 3.3. The client gets answers of 900 KB 1.5 times as fast. The rates were
measured over loopback; there, streamed bodies are still up to 17% slower than with axum, and the
client's GET of 900 KB 11% slower than with reqwest. An ordinary request costs at most 0.4% more
instructions than in 1.6.40, and 0.2% to 0.7% fewer over HTTP/2.

`giong-web` reads HTML forms into a struct, reads and sets cookies that are safe unless you say
otherwise, and redirects.

`giong` can run a build in a sandbox on Linux 5.19 or newer: build scripts and macros of your
dependencies get no network and see neither your home directory nor your `.env`. It is off for
projects you have and on in new ones. `giong add postgres`, `mysql` or `redis` puts a store into a
project that is there already. `giong dev` in a terminal has colours, one row for a request and keys
to restart, open and stop.

For those who try the native QUIC engine (`unstable-native-quic`): it was held to the RFCs sentence
by sentence, faults that a client could use against a server are fixed, and it is ahead of the
default engine in most of what was measured. The default is still faster with long transfers from 3%
packet loss on. The default engine does not change.

### Added

- **giong-cli**: a sandbox around what a build runs, on Linux (5.19 or newer, x86-64 and arm64;
  no root, no container). Build scripts and procedural macros of your dependencies get no
  network, see neither your home directory nor the `.env` files of your project nor variables that
  look like secrets, and write only their own output. A crate that asks for such a
  thing fails the build with `GIONG-E5089`, which names it and what it asked for: on 2026-08-20 a
  dependency of arrayref 0.3.10 fetched a program at build time, ran it and read the browser's
  saved logins.
  `--sandbox` and `--no-sandbox` switch it on and off for one run of `giong check`, `test`, `dev`,
  `fix`, `bench` or `image`, `GIONG_BUILD_SANDBOX=1` or `0` for a machine, and
  `build-sandbox = true` under `[package.metadata.giong]` (in a workspace,
  `[workspace.metadata.giong]`) in `Cargo.toml` for a project, in this order. It is off for
  projects that exist; `giong new` writes the line switched on where the sandbox works (in a member
  of a workspace as a comment, since the line of its root decides). Where it does not, the build
  fails with `GIONG-E5052`, except that on macOS and Windows, which have no sandbox yet, a
  project's line is only noted. It protects from what happens while a project is
  built and from nothing after: the finished program and the tests run as before, and so do
  builds that giong does not start (`cargo build`, an editor). Not in it: `giong dev --warm`,
  cross builds with zig, `sccache`, and the `cargo install` by which `giong upgrade` updates a
  command that came from there; and `giong fix` then shows compiler suggestions without
  applying them when macros of others are in the build. `giong dev` asks cargo about the project
  before each build in it (45 ms with 66 packages, 105 ms with 221) and starts what was built once
  cargo has exited, not at cargo's last message. `giong doctor` says whether it works on your
  machine, and `giong dev --background` is `GIONG-E5022` where one runs that builds another way
  ([design and tests](https://github.com/giong-run/Giong/blob/main/docs/design/build-sandbox.md)).
- **giong-web**: `Req::form::<T>()` (feature `serde`) reads what an HTML form sends
  (`application/x-www-form-urlencoded`) into a struct, as strictly as `Req::query`: a field that is
  read appears once, and a mistake is a `400` or `422` that names it. A checkbox is a `bool`.
- **giong-http, giong-web**: cookies. `Request::cookie` and `Req::cookie` read one,
  `Response::cookie(SetCookie::new(name, value))` sets one, which unless told otherwise scripts
  cannot read, other sites cannot use and only HTTPS carries (`HttpOnly`, `SameSite=Lax`,
  `Secure`). A value that would start an attribute of its own is refused, and so is a cookie that
  browsers would drop without a word.
- **giong-http, giong-web**: `Response::redirect(303, "/orders/7")`. What no URL can hold is
  percent-encoded, so no location can start a header of its own.
- **giong-web**: `Req::query` and `Req::form` also read `Vec<(String, String)>`: every key with its
  value, in order, for keys that repeat on purpose.

### Changed

- **giong-cli**: when a `Cargo.toml` cannot be read, the error (`GIONG-E5002`) also says where the
  mistake is (`Cargo.toml:4:2`), and has no colour codes of cargo's in it.
- **giong-cli**: `giong dev` in a terminal is written for a person. Its lines have colours, a
  request that giong-web logs is one short row instead of a JSON object, with the cause under a
  `5xx`, and a build of more than a second shows what cargo does on one line. A pipe, a file,
  `--json` and `.giong/dev.log` get what they always got; so does a terminal with `NO_COLOR` set or
  `TERM=dumb`, but for the keys.
- **giong-cli**: keys while `giong dev` runs in a terminal, each followed by Enter: `r` starts the
  service again without a build, `o` opens it in the browser, `c` clears the screen, `q` stops and
  `h` lists them. In the background (Ctrl-Z and `bg`, or `&`) the terminal is the shell's.
- **giong-cli**: `giong dev restart` starts the service again without a build and returns as
  `giong dev wait` does. It took `giong dev stop` and a new start, which refused requests meanwhile.
- **giong-cli**: a new command, `giong add postgres`, `mysql` or `redis`, puts a store into a project
  that is there already: the crate in `Cargo.toml` in the form giong has there, `DATABASE_URL` or
  `REDIS_URL` in `.env.example` and `.env`, and the migrations and example of `giong new`. It
  prints the lines that connect them, each with its place in the code, and never edits Rust code or
  replaces a file. Until now the pieces had to be copied by hand from another `giong new`. It is
  safe to run twice, writes all of it or nothing, has `--dry-run`, and refuses a second SQL
  database. Where `migrations/` holds another tool's files, it leaves out the build script that
  would refuse their names, and says so.
- **giong-http**: a response on an HTTP/2 connection no longer costs more the longer the connection
  lives. Each second has a new `date` header, which fills the table that HPACK shares with the peer
  within a minute, and every other header was looked for past all of them. On a connection a
  minute old the headers of a small response take 40 ns to encode instead of 111, and 118 instead
  of 522 with an `x-request-id` that is new each time. On a new connection the whole request takes
  about 1% fewer instructions. A client encodes its requests in the same way.
- **giong-http**: HTTP/2 request bodies do not wait for the network. A stream starts with a window of
  256 KiB (it was about 5 KB), so an ordinary body arrives in one go, and one body alone may have
  1 MiB on its way. With 50 ms of round trip a POST of 100 KB takes 51 ms and not 102, an upload of
  16 MiB 0.9 s and not 3.3. What a connection can make the server hold stays bounded: bodies that
  arrive side by side and use the connection's window up get the windows taken back and arrive in
  turn. A client that sends all it may and ends nothing now holds up to 2.2 MiB per connection (it
  was 1.7).
- **giong-http**: large request bodies are received where the handler gets them, over HTTPS and for
  streamed bodies too, and a streamed body is handed on in runs of pieces while the client keeps up.
  On io_uring one CPU takes 13,913 bodies of 900 KB a second (it was 4,391) and 1,811 of 5 MB (514);
  streamed, 9,410 (4,758) and 2,037 (887). Small requests cost what they did.
- **giong-http**: the client sends a large body from the caller's memory and receives large answers
  without copying them on the way: 5,082 GETs of 900 KB a second on one CPU (it was 3,393), 6,598
  POSTs (4,232), 266 downloads of 16 MiB (141). Numbers, and where axum and reqwest are still ahead:
  `bench/results/request-bodies`.
- **giong**: `recv_into` on io_uring asks the socket at once after a receive of 32 KiB or more, as
  the epoll driver always has, and not through the ring: a client that sends a large body has usually
  sent more by then.
- **giong-quic**: the datagrams of an endpoint in a tenant with a limit on its I/O
  (`giong::budget::Limits::io`) take none of its slots while they wait for the socket.
- **giong-quic**: connection IDs are drawn from a block of random bytes instead of one system
  call each, on both engines: a handshake takes 14 calls of `getrandom` for both ends together
  instead of 25.
- **giong-quic**: setting up a connection on the native engine (`unstable-native-quic`) takes 3%
  (client) to 5% (server) fewer instructions than before, 22% and 38% fewer than on quinn-proto.
  A connection of a few packets holds 18% (client) and 7% (server) less memory than before once
  it is quiet; one that carried 48 kB each way 28% less
  ([measured](bench/results/quic/native-engine-2026-12/README.md#setting-up-a-connection)).
- **giong-quic**: the native engine (`unstable-native-quic`) was read side by side with
  quinn-proto and held to RFC 9000, 9001, 9002, 9221 and 9368 sentence by sentence, and what was
  found wrong is fixed with a test: loss recovery and congestion control, streams, network changes,
  the handshake, key updates, the driver
  ([list](giong-quic/DESIGN.md#6-the-native-engine-against-quinn-proto-december-2026)). Its
  sender's CPU no longer grows with what is in flight
  ([measured](bench/results/quic/native-engine-2026-12/README.md)). What it does not meet, or in
  part, stands first in the table of RFC 9000's requirements with their code and tests
  ([table](giong-quic/docs/rfc9000.md)).
- **giong-quic**: `GIONG_QUIC_ENGINE` refuses a value this build has no engine for
  (`GIONG-E3601`) instead of running quinn-proto without a word: `native` needs the
  `unstable-native-quic` feature.
- **giong-quic**: the native engine (`unstable-native-quic`) reads `GIONG_QUIC_RETRY` and
  `GIONG_QUIC_KEY_UPDATE_AFTER` only in a build for the QUIC interop runner
  (`--cfg giong_quic_interop`).
- **giong-quic**: the native engine (`unstable-native-quic`) gets more through paths that lose
  packets. At 100 Mbit/s and 50 ms a transfer to a quinn-proto receiver takes 12% less time than
  before at 0.1 and 1% loss and 8% less at 5%, 1 MiB at 10 to 30% loss 5 to 22% less; with the
  native engine on both sides it is 13% less at 5% and 13 to 36% less at 10 to 30%. quinn-proto,
  the default engine, is still faster with long transfers from 3% loss on: the native one takes 1%
  longer there, 5.5% longer at 5%, and 1.15 to 3.23 times as long at 10 to 30%
  ([measured](bench/results/quic/native-engine-2026-12/README.md#10-loss-and-more-and-short-round-trips)).
- **giong-quic**: a server on the native engine that has data from a client whose last handshake
  message was lost asks for it at once instead of waiting for the client's timer. Of 25,000
  handshakes with a quinn-proto client over a path that loses 30% of the packets one by one, a
  native server gives up 95 instead of 154 (quinn-proto on both ends: 109).
- **giong-quic**: a small request costs a server on the native engine (`unstable-native-quic`)
  29% fewer instructions in user space, 23% fewer than on the default engine: 100 bytes for
  100 bytes, 128 at a time over 8 connections.
- **giong-quic**: connections and endpoints of the native engine (`unstable-native-quic`) give
  back the memory of a transfer once it is over: after 1 MB each way a quiet client connection
  holds 16 kB instead of 94, a server's 11 kB instead of 84. Full datagrams use the whole MTU
  ([measured](bench/results/quic/native-engine-2026-12/README.md#after-a-transfer)).

### Fixed

- **giong-tls**: a certificate authority's check (`acme-tls/1`) that names the server with a trailing
  dot, `example.com.`, is answered as one for `example.com`. It was taken for a name with no order
  open and failed.
- **giong-cli**: `giong dev` passes variables on whose names a shell cannot use, such as
  `CC_x86_64-unknown-linux-gnu`. The first build had them and no build after a save did.
- **giong-cli**: `giong test` fails and says how many tests failed also where their names were not
  printed: it exited with 0 after `giong test -- -q -- --nocapture`. And what a test prints no longer
  counts as a failure or as a compile error where cargo says that all passed: `giong test -- --
  --show-output` failed for every test that printed anything.
- **giong-cli**: `giong test` names the compiler's error also with `CARGO_TERM_COLOR=always`, as CI
  often sets it. It said "cargo test failed without a test failing".
- **giong-cli**: `giong dev --background --ui` prints the address of the dashboard, `dashboard` in
  the JSON. The address, with the token that opens the page, was only in `.giong/runner.log`.
- **giong**: `signal::listen` works again after a first call that failed. A first call made while
  the process had no free file descriptor made every later one fail with the same error, for the
  life of the process. Now the next call tries again.
- **giong**: a child process that is dropped while it runs no longer takes up an operation of the
  `Budget` of whoever dropped it. The task that waits for its exit held one until then, so with
  `Limits::io` a few such children stopped all I/O of the budget.
- **giong-tls**: `ktls_support` no longer remembers a probe that could not be made. If the process
  had no free file descriptor at the first call, kernel TLS was unavailable for its whole life, and
  `Ktls::Required` failed. Now the next call probes again; what the kernel answered is still asked
  for only once.
- **giong-postgres**, **giong-mysql**: a pool connects again once the machine's certificate
  authorities can be loaded. If they could not be at its first connection (no free file descriptor,
  a file not there yet), every later connection of the pool failed with that error. Now each
  connection tries again until they have been loaded once.
- **giong-tls**: `TlsConnector::with_system_roots` and `system_roots` fail with `GIONG-E2002`, which
  has the system's error, when a directory of certificates (`SSL_CERT_DIR`, or `/etc/ssl/certs`
  without a bundle) cannot be read for want of a file descriptor. They reported that the machine has
  no certificate authorities, or went on with only some of them.
- **giong-mysql**: a statement whose future is no longer polled does not stop the others of its
  connection when the server is at its `max_prepared_stmt_count`. Prepares take turns there, and
  such a statement kept its turn for good. Each of these prepares now runs in a task of its own.
- **giong-redis**: a `Cluster` command whose future is no longer polled does not stop the others. The
  first command for a node opened the connection inside its own future, and the first one that
  needed the slot map read it there; all others waited for that without a limit. Both now run in a
  task of their own.
- **giong-http**: a server that starts while the process has no file descriptor to spare looks again
  later for the container's memory limit and the memory left. It kept that one failure for the life
  of the process: `min_free_memory` and the default of `max_buffered_request_bytes` then went by the
  machine's memory, or by none, and no longer protected a container from the OOM killer.
- **giong-http**: one `https` request of a client made while the machine's certificate authorities
  could not be loaded no longer makes every later one fail, on every clone of the client, with
  `no certificate authorities to check HTTPS servers against`. They are loaded by the next request,
  and kept once that worked.
- **giong-http**: a server with a short `max_queue_delay` lowers the delay that its worker goes by for
  as long as it accepts connections or has one open. It did for good: once a server with 5 ms had
  served one request and ended, another on the worker with 2 s refused most of its requests under
  load. A second runtime on the same thread also measures the delay; the worker did not if the first
  runtime had ended while it was measuring.
- **giong-http**: what is sent on a WebSocket is written outside the budgets (`giong::budget`) of the
  tasks that send on it. The first to queue a frame wrote for all: with its `Limits::io` used up by
  another operation, nobody's messages went out until that one was done. On Windows, the task that
  keeps the buffers of large uploads is outside the budget of the first upload too.
- **giong-http**: `Client::websocket` with a `ws://` URL goes through an HTTP proxy in a `CONNECT`
  tunnel, as `wss://` does and RFC 6455 asks for. The upgrade request was sent to the proxy itself,
  without the proxy's credentials, and proxies refused it.
- **giong-web**: a process whose first log line comes while it can start no thread (a container at its
  PID limit) still logs. Starting the thread that writes the log was tried once, so no line came out
  for the life of the process, and `flush_logs` waited its 2 s in vain. Now the worker writes such a
  line itself, and the next one tries again to start the thread.
- **giong-web**: a log line of more than 1 MiB (an error with a very long cause), which is dropped, no
  longer holds up the lines after it. Those of the same worker waited until 64 KiB were there or
  another thread logged. The `log_dropped` line names the right worker, also when its thread had
  logged before the runtime started.
- **giong-web**: `middleware::Otlp` exports in every runtime of a thread. Only the first one did: after
  it had ended, a later `block_on` on the same thread sent no spans and said nothing, with the same
  middleware or a new one. The span of a request that ends outside a runtime, such as one dropped
  after it, is counted in `giong_otlp_spans_dropped_total` and reported with `GIONG-E1219`. A clock
  that is set back no longer silences these reports until it is where it was.
- **giong-mcp**: on Windows, a first start of Winsock that fails is tried again when the server looks
  whether a Unix socket is stale. It was taken as done, and a stale socket then as one in use.
- **giong**: a name lookup whose future is no longer polled does not stop the others. A worker asks
  the servers for a name once at a time, and the first lookup did that inside its own future: every
  later `TcpStream::connect` or `lookup_host` of that name on the worker waited for it without a
  limit. The servers are now asked by a task of its own. A lookup that is dropped leaves it to the
  others that wait, which do not ask again, and the last one to be dropped ends it.
- **giong-http**: a client request whose future is no longer polled (kept after a `select!` that went
  on with something else, say) does not stop the client's other requests to the same origin. The
  first request to an HTTP/2 or HTTP/3 origin, and to an `https` one not known yet, opened inside
  its own future the connection that all others wait for, and they failed when their time was up.
  Such a connection is now opened by a task of its own. If the request that needed it first is
  dropped, it goes on for the others that wait; when none is left, it is given up. Nor is the room
  that a finished request leaves on an HTTP/2 connection lost with a waiting one that is not polled:
  the next in line is told of it.
- **giong-http**: a client request whose time is up says so when no connection to the server could be
  opened. If it had spent the time in line behind others that failed to connect, its error only said
  that the server may be slow.
- **giong-redis**, **giong-postgres**, **giong-mysql**: a pool connects again once the server is back,
  whoever waits for it. After a failed connect it makes one attempt at a time, and the attempt ran
  in the future of the task that asked first: polled once and then only kept (in a set of futures
  whose task does something else, say), it stopped every other command, statement, `take` and `get`
  of the pool. Attempts now run in a task of the pool's own, and a connection that its task does not
  come for serves the others.
- **giong-redis**, **giong-postgres**, **giong-mysql**: a `take` or `get` that waits in line and is no
  longer polled does not stop those behind it, nor, in a pool of one connection, the commands and
  statements. They passed over the free connection until their wait timeout. Now the task that does
  not take it when woken is left out, and has its place back when it is polled again. The same
  holds in giong-postgres for a statement that waits for room (`Pool::max_pipeline`); a statement
  that waited behind it already goes on within a second.
- **giong-redis**, **giong-postgres**, **giong-mysql**: the error of a pool's wait timeout
  (`GIONG-E3209`, `GIONG-E3009`, `GIONG-E3109`) says when no connection is open, when one is being
  opened, and with what error the last attempt failed. With a server that did not answer it said
  `all 8 are taken` and advised a larger `max_size`, though none was open.
- **giong**: on epoll and kqueue a worker's table of sockets takes the same memory for the same number
  of them. It was up to twice as large (80 bytes for each place) by which of a program's first two
  sockets was registered first.
- **giong-cli**: `giong dev` says why a service ended also when a busy disk holds up the log. Half a
  second after the end it took what it had read by then: a port in use was told as a panic to fix in
  the code (GIONG-E5017 in place of GIONG-E5014), without the service's last lines.
- **giong-cli**: `giong db migrate` leaves a migration that has no statement yet, as `giong db new`
  writes it, for when it has one, as the service does at its start. It was recorded as applied, and
  the SQL written into it afterwards was refused as a change (`GIONG-E5043`).
- **giong-cli**: `giong db up` finds a store written as `giong-postgres.workspace = true`.
- **giong-http**: the errors of a request body that was cut short or malformed (`GIONG-E1112`,
  `GIONG-E1113`) no longer speak of an HTTP/2 stream when the request came over HTTP/3.
- **giong-http**: on Linux, a server that reads bodies of some hundred KB gave each read buffer back
  to the system and faulted it in again for the next request, about 140 page faults a request. The
  buffers are kept while uploads go on, and given back once they stop.
- **giong-quic**: a server that sends faster than its network interface takes the data keeps its
  datagrams in order, builds no more than the socket has room for, and lets the connection go first
  that has sent least. Datagrams that waited for the socket were passed by later ones, which the
  connection took for loss. While connections wait, the sockets of all workers together hold about
  what the interface takes in 4 ms, at least 8 kB each, where the kernel says what is in them
  (Linux). Beside 20 downloads from four workers on a 50 Mbit/s interface that lost nothing, a
  request of 100 bytes took 0.12 seconds and up to 1.8 (now 0.01 and 0.04), a new client up to 5.5
  seconds to connect (now 0.04), and an answer of 1 MB with 100 ms on the way 1.4 seconds (now
  0.94). Downloads the false losses had kept below the interface's rate fill it now, 1.2 to 1.6
  times as much, and what is beside them can take longer for it: at worst 0.94 seconds instead of
  0.87 for 1 MB, from a worker that is busy for 3 ms at a time.
- **giong-quic**: a client that closes its connection and goes on sending no longer costs a server
  whose network interface is full 14 KB of memory a datagram, on the default QUIC engine.
- **giong-quic**: datagrams are never fragmented on the way (RFC 9000, 14), so path MTU
  discovery finds what the path carries; and a batch the interface refuses for its size goes out
  a datagram at a time instead of being lost. Both engines.
- **giong-quic**: the native engine (`unstable-native-quic`) answers as the default one does where
  it did not: `idle_timeout(Duration::ZERO)` is no idle timeout (it closed every connection at
  once), a stream finished twice fails the second time, one that is over has no priority to set, a
  reader that stopped its stream reads the end and not the reset that answers it, an empty write to
  a stream of refused early data fails with `GIONG-E3605`, and a full server has a client give way
  by the same rule.
- **giong-quic**: the native engine (`unstable-native-quic`) keeps its rate on paths that reorder
  packets: 81.0 Mbit/s instead of 3.2 at 100 Mbit/s and 50 ms with 1% of the packets overtaken by 1
  to 20 later ones. One that arrives after it was taken for lost makes the path more patient, and
  no longer makes the congestion window smaller for good. The default engine still slows down as
  before (3.3 Mbit/s)
  ([measured](bench/results/quic/native-engine-2026-12/README.md#paths-that-reorder)).
- **giong-quic**: a transfer both ways on the native engine (`unstable-native-quic`) no longer goes
  on in 1,200-byte datagrams for a minute after congestion losses, which it took for a path that got
  narrower.
- **giong-cli**: `giong test` with `--nocapture` always names the test that failed and has its
  message. A panic is written to standard error and the list of the names to standard output; when
  the panic was read in the middle of the list, the name was missing from the findings, or the
  message from its test.

### Security

- **giong-quic**: on the native engine (`unstable-native-quic`) a client that was let in could pick
  a stateless reset token that swallowed other clients' first packets, have up to twelve times
  what it sent go to an address not validated when its early data came late, and have the server
  remember without a bound what it had sent, by changing its address with every packet. A handshake
  not finished could hold 256 KiB of packets that came too early.

## [1.6.40] - 2026-12-27

This release is about one task that harms the others, in a program that handles many requests in
one process. Three things to look at first. A server whose log collector had ended, so that
nobody read its stderr any more, stopped accepting connections on a worker as soon as `giong`
itself had a line to write there, for example about a client over `max_connections_per_ip`. With
a `giong::budget::Budget` per tenant, a pooled connection of `giong-postgres`, `giong-mysql`,
`giong-redis` or the HTTP client belonged to the tenant that opened it, and the queries of all
the others waited when that one had used up its share. And a sealed service without
`FileAccess::ReadWrite` could still change the mode and the owner of a file it had open, so one
that ran as root could open a file it only reads to everybody.

What changes for you: after `giong::sandbox::seal` with less than `FileAccess::ReadWrite`,
`File::set_permissions`, `fchown` and changes of extended attributes fail with `EPERM` on open
files as well. Call them before the seal, or ask for `ReadWrite`.

Large answers leave faster. On Linux with one server CPU and 16 connections, answers of 16 MiB
over HTTP/2 and TLS go from 1,928 to 3,022 MB/s, and a body streamed in pieces of 4 KiB from 717
to 2,752 MB/s over HTTP/1.1 and from 628 to 1,747 over HTTP/2 with TLS. A piece with nothing
ready behind it is still written at once, so event streams do not wait. All of it was measured
over loopback. Streamed bodies over HTTP/1.1 are still 3% to 22% slower there than with axum.
Small requests cost no more instructions than in 1.6.39, and up to 0.4% fewer.

HTTPS clients, database connections over TLS and OTLP exports now work in a service that has
sealed itself without file access: the machine's certificate authorities are read before the
seal. A waker or a destructor of your own that panics costs the task it belongs to and no other;
before, it could end the runtime, or leave everybody on a shared database connection waiting.
What a runtime gives up last when it stops is closed too.

`giong dev` starts a new build 3 ms after cargo's last message instead of 26, on a busy Linux
machine. It shows a panic with the frames of your own code, on Windows too, says what a service
that stops as it starts said last, and names the variable to set in `.env`. `giong db` and `giong
bench` use the database that `giong dev` uses in a member of a workspace. The MCP server library
`giong-mcp-server` is on crates.io.

### Added

- **giong-mcp-server** is on crates.io.

### Changed

- **giong-cli**: `giong dev` starts the new build, and tells a compiler error, as soon as cargo
  says that the build is done, not once cargo has exited, and it no longer reads the whole new
  binary first to see whether that one serves already. From cargo's last message to the start of
  the service a save took 26 ms and takes 3 (web template, medians on a busy Linux machine).
- **giong-cli**: `giong check` no longer asks whether clippy is installed before it runs it, only
  when it could not run. With nothing to compile it takes 144 ms instead of 189 (medians, the
  same machine).
- **giong-tls**: what is left of a write after 64 KiB, if it is no more than 16 KiB, is encrypted and
  sent with them and not in a send of its own. HTTP/2 writes 64 KiB and a few bytes at a time, so
  each of its writes was two sends, and on io_uring the small one kept the large ones of other
  connections waiting. Answers of 16 MiB over HTTP/2 and TLS, one server CPU: 16 connections 57%
  more MB/s from memory and 55% more from a file, one connection 17% and 14% more
  (`bench/results/downloads`).
- **giong-http**: small pieces of a streamed body (`Body::channel`) that are ready one after the
  other leave in one write of about 64 KiB, over HTTP/1.1 and HTTP/2, and not in a write each. A
  piece with nothing ready behind it is written at once, as before. A body sent in pieces of 4 KiB
  over 16 connections: 717 -> 2,752 MB/s over HTTP/1.1, 726 -> 1,866 with TLS, 628 -> 1,747 over
  HTTP/2; in pieces of 16 KiB 17 to 49% more.

### Fixed

- **giong**: on io_uring, a socket that the runtime gave up last of all when it stopped stayed open
  for as long as the process ran, and its peer waited for the end: one that a buffer owns whose
  write was still under way, or a task whose last owner is the waker of a future that outlives the
  runtime. A buffer that such a task was writing and that panics when it is dropped did so out of
  `block_on`. So did a task that such a buffer spawned.
- **giong-cli**: `giong db` and `giong bench` count a relative SQLite path from the directory
  `giong dev` starts the service in, the root of the workspace. In a member, `giong db status` said
  that the file the running service had open is not made yet, `giong db reset` left it alone, and
  `giong bench` started the service on another, new file.
- **giong-cli**: a database that `giong db up` started in a member of a workspace is recorded at the
  root of the workspace, so `giong dev status` lists it, `giong dev stop` stops it and the next
  `giong dev` starts it again.
- **giong-cli**: the tools of `giong mcp` go on working after `giong upgrade --self` replaced the
  command, where on Linux every call failed until the agent's session was started again. A line that
  is not UTF-8 gets a JSON-RPC error instead of ending the server, and a `dir` that is not there is
  named.
- **giong-cli**: `giong routes`, `giong top` and `giong openapi` say that `giong dev` runs and why
  nothing serves after a build that failed, or that the service has a `GIONG_MCP` of its own, not
  that `giong dev` has to be started.
- **giong-cli**: a command from another tool gets the right hint. `giong list` was told
  `giong test`, `giong ci` `giong ai` and `giong docker` `giong doctor`; words such as `runserver`,
  `studio`, `makemigrations` and `audit` name the command, or the tool, that does it.
- **giong-cli**: `giong ai init` no longer calls files current that it could not write or read,
  `giong upgrade --dry-run` no longer says `Would nothing`, and `giong explain E0425` says when it
  is `rustc` that is missing.
- **giong-cli**: an empty `GIONG_LATEST` counts as not set, where `giong upgrade` refused to run.
- **giong-cli**: `giong dev stop` stops only containers that `giong db up` named, whatever a cloned
  project's `.giong/processes.json` lists.
- **giong-cli**: in a project that several users share, the `giong dev` of another user counts as
  running. `giong dev status` called it stopped, `giong dev stop` deleted its state, and a second
  `giong dev` started beside it.
- **giong-cli**: `giong env` and `giong db` in a member of a workspace go on with the settings of the
  workspace while cargo cannot read it, for example because another member's Cargo.toml is half
  written.
- **giong-cli**: `giong dev` no longer calls a service started because another `giong dev` looked
  whether the port is free. That look listens on the port for a moment; a start that found it there
  counted it as the answer of its own service, and said `serving` before the service listened, or
  when the port was then the other one's. It could also wait for all of `--ready-timeout` when the
  look came just before the start. Windows, and services that bind their port by themselves.
- **giong**: on Windows, a DNS lookup no longer fails or asks its server twice when Windows refuses
  the query's new UDP socket a port for a moment (`WSAENOBUFS`, a few lookups in a million on
  a busy machine): the port is asked for again.
- **giong**: `File::close` closes the file also when it is given up while it waits for an I/O slot
  of a `Budget`, as its documentation promises. The descriptor stayed open for as long as the
  process ran.
- **giong-cli**: the terminal of `giong dev`, and `giong dev logs --follow`, cut a backtrace to the
  frames of the project's own code, as `giong dev logs` does. A panic in a handler printed 83
  frames after its message, which was then no longer on the screen. `giong dev logs` showed most of
  them too when a request was logged between two frames. `.giong/dev.log` has them all.
- **giong-cli**: on Windows a panic of a service that `giong dev` runs has its backtrace. It said
  `stack backtrace:` and not one frame: `giong dev` runs a copy of the program there, so that cargo
  can write the next one, and the symbols, which Windows looks for beside the program, had stayed
  behind.
- **giong-cli**: `giong dev --background` says that it builds, and a build that compiles
  dependencies says after 4 s and then every 10 s how many crates are done. The first start of a
  new project said nothing for a minute.
- **giong-cli**: a service that stops as it starts is reported with what it said last, such as
  `API_KEY is not set`, and with the variable to set or correct in `.env`. It was "the service
  stopped with status 1" and the advice to fix the code.
- **giong-cli**: a migration that fails when the service starts has the file, by its path from the
  root of the workspace, and with SQLite the line (in projects made from now on), and one fix. The
  message had the rest of the file in it.
- **giong-cli**: a `Cargo.toml` that cargo cannot read is reported with its line, and a failure of
  cargo starts at its error, not at what cargo did before it.
- **giong-cli**: `giong dev status` names a worker that a handler holds (`GIONG-E5055`, as a
  warning), and `giong routes` and `giong openapi` fail with the same code when every worker is
  held. `giong dev status` said that all was well, and `giong routes` that the service had no
  routes.
- **giong-cli**: the fix for a `LISTEN` that is no address is one to copy, with the port that was
  written. It spoke of `localhost` whatever was wrong.
- **giong-cli**: a new gRPC project reports a mistake in its `.proto` as one line with the place,
  not as a panic of `build.rs`. The README of a new project no longer says that its tests read
  `.env` when they do not.
- **giong-cli**: the advice for blocking code names `giong::spawn_blocking` and
  `giong::spawn_compute`, in `giong check`, `giong top`, the error pages and the `AGENTS.md` of a
  new project. It said a thread of its own.
- **giong-cli**: the comment that `giong db new` writes says how the file is applied in this
  project. It spoke of PostgreSQL in a project with SQLite.
- **giong-cli**: the tests of a new worker project on MySQL no longer fail now and then. They
  counted on the order of two jobs, and on the first claim finding the only one. A claim that finds
  its queue empty locks the first job of the next queue for an instant, and a claim there passes
  over a locked job. The test with four claimers now fails when a job runs twice, on PostgreSQL too.
- **giong**, **giong-http**, **giong-gateway**, **giong-mcp**, **giong-tls**, **giong-quic**,
  **giong-durable**: a service goes on when nobody reads its stderr any more, the log collector at
  the other end of the pipe having ended. A line of giong's own (a sandbox in audit mode, a hang,
  requests refused under load) panicked then, and the task that wrote it was lost. For a server
  that was the task that accepts connections: the first one that it refused, for
  `max_connections_per_ip` or for want of memory or open files, was the last that it took on that
  worker. A runtime that had something to say as it started did not start.
- **giong-postgres**, **giong-mysql**, **giong-redis**, **giong-http** (client): a pooled
  connection no longer belongs to the `giong::budget::Budget` of the task that needed it first. Its
  tasks took places of that tenant for as long as it was open, and its reads and writes waited for
  that tenant's I/O slots: once those were taken, the requests of every other tenant on the
  connection waited too, and with a limit of one the connection stood still at once. The first
  connection of `Cluster::connect` and the task that reads the slot map of a Redis Cluster again
  after a redirection are outside that budget too.
- **giong-http**: so is the task that measures the delay of a worker for `max_queue_delay`, which
  the first request started.
- **giong**: a DNS lookup that several tasks wait for is charged to the budget of none of them. One
  asked again over TCP waited for the I/O slots of the task that asked first, and timed out for
  all.
- **giong-web**: neither is the task that exports the spans of `Otlp`.
- **giong-http** (`unstable-handoff`): a connection that a server takes over at a deploy is charged
  to the budget in which that server runs, as those are that it accepts itself. In 1.6.39 it was
  charged to none.
- **giong**: a handshake of an `IpcListener` no longer belongs to the `giong::budget::Budget` of the
  task whose `accept` took the connection. Any `accept` of the listener may return it, but it waited
  for that tenant's I/O slots: while those were taken, a client that had done its part was refused
  after 5 seconds, also when a task outside the budget waited in `accept`.
- **giong**: `Scope::run` no longer borrows the body that it polls as a whole to see whether it has
  finished. A body that holds a borrow of its own variables across an `.await` was borrowed
  twice, which Miri reported as undefined behaviour in the tests of a program that uses a scope.
- **giong-tls**, **giong-http**, **giong-postgres**, **giong-mysql**, **giong-redis**,
  **giong-web**, **giong-gateway**: HTTPS requests, TLS connections to a database, OTLP
  exports over HTTPS and `https` engines of a gateway in a service that seals itself work
  after `giong::sandbox::seal` with `FileAccess::None`. The machine's certificate
  authorities were read when the first connection needed them, which a sealed sandbox no
  longer allows, and the error blamed the machine ("install the ca-certificates package") or
  advised to turn TLS off. Now `seal` reads them when a client, a pool or a connector that
  may need them was made before it, and the error for one that is made too late says so.
- **giong-tls**: `TlsConnector::with_system_roots` and `system_roots` name the machine's
  bundle of certificates when they cannot read it, with `GIONG-E2002`. The error was the
  system's alone ("Permission denied").
- **giong**: a panic in a waker that the application wrote itself (`std::task::Wake`) no longer
  ends the runtime when a timer, an operation or an awaited task calls it. Only that wake-up is
  lost, and the panic hook reports it, as with a panic in a task. One called for a signal no longer
  keeps every later signal from waking whoever waits for it. Whoever sends on a channel, or drops
  its end, no longer gets the panic of the waker it calls, which aborted the process when it was a
  task that panicked itself (a send on the unstable `sync::local` still gets it). Where one call
  wakes several (a place given up in a `Budget`, `Notify::notify_waiters`, a channel closed on its
  senders) the others are woken. Nor does such a panic end the guard of `Builder::wait_guard`, which
  wakes whoever waits for a mutex to read again who has it.
- **giong**: a panic in the destructor of what the runtime drops by itself, the buffer of a
  cancelled operation or the last reference to a waker, no longer ends the runtime. Nor does it keep
  a dropped socket open or an operation from being cancelled, whose buffer the kernel then wrote to
  when it was freed. When the runtime stopped, such a panic came out of `block_on` with the rest
  left as it was, and no other runtime could start on that thread (`GIONG-E0012`). What the panic
  carries may panic too when it is dropped: that ended the worker, or, with the value of a
  `spawn_blocking` or `spawn_compute` whose handle was gone, cost the lane a thread for good.
- **giong**: where several tasks wait on one listener or UDP socket, a waker of one that panics
  when it is dropped or cloned no longer costs the next task its wake-up, or the task that was just
  served its connection or datagram. When the event loop called it, it ended the runtime.
- **giong**: a waker made by hand that panics when it is cloned no longer leaves a bounded channel
  or a `Semaphore` counting a task that does not wait, after which nobody else got room or a
  permit. A receive on a bounded channel that has its value returns it whatever the clone does: the
  value was lost, and the sender given its room never heard of it.
- **giong**: on epoll, an operation that could not start because the waker it called panicked keeps
  no I/O slot of its `Budget`, and is not counted as one under way. On epoll as well, a file whose
  operation could not start because the waker panicked when it was cloned is closed when it is
  dropped: it stayed open for good.
- **giong**: a value whose destructor panics no longer keeps others waiting for good: the senders
  of a bounded channel whose receiver is dropped with it, and the receivers of a `watch` channel in
  which it is replaced.
- **giong**: `Budget::reserve`, the handles of `spawn_on`, `spawn_blocking`, `spawn_compute` and
  `Scope::spawn`, and the accept of a listener that workers share let go of a waker without their
  own lock too: one that owns what they wait for made the thread wait for itself for good. And a
  bounded channel that tells a task to yield calls its waker without the lock, as does a second
  `TcpListener` or `UdpSocket` on an address on Windows, which wakes the task that waits on the
  first.
- **giong-postgres**, **giong-mysql**, **giong-redis**, **giong-http**: a panic in a waker that the
  application wrote no longer ends the task that reads a connection which others share, after which
  their queries or HTTP/2 requests on it waited for good or until they timed out. Whoever gives a
  connection back to a pool, or sends a piece of a body, no longer gets the panic of the task that
  waits for it.
- **giong-tls**: nor does a task that sends on a `TlsStream` get that of another that waits to send
  on it, and the others that wait are woken.
- **giong-http**: whoever sends a response body piece by piece, or reads a request's, may do so on
  an executor of its own that runs or drops the task as soon as its waker is called. The body was
  still borrowed then: the client never got the end of the response, or the process aborted.
- **giong-http** (`unstable-handoff`): a waker of the program's own that polls `Server::serve` and
  panics no longer ends the hand-over at a shutdown. The connections whose requests were still
  being answered were lost, and the shutdown took 30 seconds longer (`Server::write_timeout`).

### Security

- **giong**: after `giong::sandbox::seal` with less than `FileAccess::ReadWrite`, a process
  can no longer set the mode, owner and extended attributes of a file it has open
  (`fchmod`, `fchown`, `fsetxattr`, `fremovexattr`), as it could not by path. A sealed
  service that ran as root, or as the owner of a file it only reads, could still open that
  file to others. The self-proof tries a change of mode. A service that calls
  `File::set_permissions` or `fchown` after the seal now gets `EPERM`: call them before it,
  or give the sandbox `FileAccess::ReadWrite`. With `Sandbox::audit` the kernel's audit log
  shows such calls. An effect manifest with a directory to write in still allows them.
- **giong**: `file_setattr` (Linux 6.17), which sets a file's `chattr` flags by path, is
  refused with the other changes by path.

## [1.6.39] - 2026-12-27

This release closes holes in three places: take it soon if you serve HTTP/3, use the sandbox, or
share a `giong-postgres` pool between tasks that change role or settings. An HTTP/3 or
`giong-quic` server on the default engine, in every release since 1.3.0, could be made to send to
addresses that never asked: a client that can forge source addresses drew 2,526 bytes to each of
any number of them for as little as 33. Now it is followed to a few addresses, and each gets no
more than RFC 9000 allows. In the sandbox, on Linux 7.0 or newer, a service started by a process
that was allowed more kept what that process was allowed, while the report said that its own
limits applied: code that took over a `ReadOnly` service could still write and delete files,
unless the service had called `seal()`. That is so since 1.6.0. And a sealed process with
`Network::None` could still send to the machine's Unix datagram sockets, such as the system
log's. In a `giong-postgres` pool, when the reset between two tasks failed, the next task's
statements ran in the session of the one before, with its role and its settings; the server ends
that session now. Two smaller ones are listed below.

What changes for you: `Client::transaction()` of `giong-postgres` no longer waits for the answer
to `BEGIN`, which saves a round trip, so an error from `BEGIN` comes from the transaction's first
statement. The pool uses the connection that was used last, so one that you do not need reaches
its idle timeout. `middleware::Jwt` remembers the signatures it has verified: on one core with
1,000 tokens in use, 121,300 requests a second instead of 12,300 with `ES256`; a token seen for
the first time costs up to 0.7 µs more. Two processes that bind one port at the same moment no
longer both get it. A QUIC server with a session store that outlives the process does one full
handshake more for each client after this update.

New, all off until you ask for them: `Builder::wait_guard` reports tasks that wait in
`giong::sync` for too long and names the reason; `Server::spread_connections` lets a worker with
too much of the load shed connections; `BodySender::send_shared` sends one allocation to
thousands of subscribers, with 65% less CPU for events of 64 KiB over HTTP/1.1;
`Pool::max_pipeline` limits what one Postgres connection takes on; and
`Listener::set_auto_reconnect(false)` leaves reconnecting to you. The last of these is by
@concacotdua, who also proposed `send_shared`.

An open event stream over HTTP/1.1 costs the server 1,359 bytes instead of 9,991. On macOS
`giong-http` with one worker answers 9% more requests, and `fs::read` of 4 KB files is 1.6 to 1.9
times as fast, measured on an M4; with four workers on that machine, which the load fills,
servers answer 0.5% to 1.3% fewer. On Windows Server 2025, on one CPU, a server answers 23% more
small requests over 16 connections, and `fs::read` of small files by 16 tasks is 2.1 times as
fast; over 256 connections a bare server lost 15% and 17% on two of 16 Windows Server 2022
machines and gained on the other 14. The fixes cost CPU: an HTTP/1.1 request takes 0.4% to 0.7%
more instructions than in 1.6.38, and a Postgres query 0.7% to 0.8% more.

`giong dev` says that a change does not compile after 124 ms instead of 346, `giong dev status`
gives the cause of a failed build or a 5xx, each git worktree gets its own port, and a new
project passes its own CI under any name. On macOS, restart programs that run an older `giong`,
such as an editor's `giong mcp`: they do not see a `giong dev` of this version. The rest is
fixes, more than a hundred of them, most in `giong::sync`, the default QUIC engine, the HTTP/3
client and Redis failover: a wait that could last for ever, a statement that never got its turn
in a busy database pool, memory kept for tasks that had given up, a write lost.

### Added

- **giong-http**: `BodySender::send_shared(piece: Arc<[u8]>)` sends a piece of a streamed body from
  an allocation that other bodies may be sending too, so that an event rendered once goes to
  thousands of subscribers without a copy for each. It is `send` in every other respect. Over plain
  HTTP/1.1 (and kernel TLS) a piece of 4 KiB or more is written from where it is; HTTP/2, HTTP/3 and
  TLS in the process copy or encrypt what they are sending at the moment, and leave the rest where it
  is. Measured against `send(frame.to_vec())` with 2,000 subscribers over loopback, an event of
  64 KiB takes 65% less server CPU per delivery over HTTP/1.1 (38% with 10,000 subscribers), 42%
  less over HTTP/2 and 25% less over TLS; one of 4 KiB takes 26% less over HTTP/1.1 and about the
  same over the others; one of 200 bytes the same everywhere. With 4,000 subscribers that have
  stopped reading events of 64 KiB, the process holds 119 MiB instead of 798
  ([#1181](https://github.com/giong-run/Giong/issues/1181), thanks to
  [@concacotdua](https://github.com/concacotdua)).
- **giong-mcp-server** (in the repository, not on crates.io yet): a library for writing MCP
  servers on giong. A tool, a prompt or a resource is an `async fn`; the JSON Schema of its arguments comes from the
  argument type's own `Deserialize`, without macros, and arguments are read strictly, with a
  hint for the model when a name is misspelt. Over Streamable HTTP and stdio, for MCP 2026-07-28
  and the three versions before it. URI templates give handlers their parts as typed fields and
  refuse a path that leads out of a directory; `Updates` tells clients that listen of a resource
  that has changed. `call.ask(...)?` puts a question to the user in the middle of a call, without
  a session: the client holds the answers so far, signed, and `call.once(...)` keeps work from
  being done again. A small tool answers 6.1x the calls of rmcp 3.17.0 on 2 CPUs with 5.7x less
  CPU time for each (`bench/mcp.sh`, raw data in `bench/results/mcp`).
- **giong**: `error::Code` has the codes of giong-mcp-server, `GIONG-E4500` to `GIONG-E4505`.
- **giong-postgres**: `Listener::set_auto_reconnect(false)` returns the disconnect to applications that coordinate retries across listeners, thanks to [@concacotdua](https://github.com/concacotdua).
- **giong-postgres**: `Pool::max_pipeline` limits how many statements the pool's statement
  methods keep on one connection (1,024 by default, as before). A statement that was sent runs
  on the server although its caller has given up, so a server that slows down can collect
  seconds of such work, and a service whose clients try again may not come back when it
  recovers. What prevents that is limit × time of one statement + `wait_timeout` below the time
  clients wait: with clients that wait a second, a limit of 16 and 300 ms, a service whose
  statements had taken 30 ms instead of 10 for a while answered all 530 requests/s again in the
  first second, and none for the minute measured with the defaults.
- **giong-http**: `Server::spread_connections(true)`, off by default: a worker that has had more
  than twice the work of the least loaded one for a fifth of a second closes the connection after
  up to one in ten of its answers (`Connection: close`, or a `GOAWAY` over HTTP/2), so that the
  client opens another, which another worker may accept. A connection never changes its worker,
  and most HTTP clients reuse the one they used last, so after a slow spell of a database one
  worker could keep three quarters of the load for as long as the clients kept their connections:
  15 to 30 s after one of 10 s the median answer still took 110 ms (io_uring) and 91 ms (epoll)
  instead of 10, and 8 of 12 runs did not recover before they ended. With this on all 12 were
  back after 2 to 3 s (`bench/results/spread`). Not for browsers that connect directly over HTTP/2:
  they now and then fail a request when a connection closes.
- **giong**: `Builder::wait_guard(Duration)`, off by default: reports tasks that wait in
  `giong::sync` for that long, with the reason. Such a hang blocks no thread and uses no CPU,
  so nothing showed it before. The one hardest to find is a *futurelock*: a lock, a permit or
  a bounded channel's free slot handed to a future that its task keeps but no longer polls,
  such as the `&mut` arm of a `select!` while another arm awaits. It also names a task waiting
  for its own lock, locks taken in opposite orders, and a lock held too long, with the task
  that took it: one JSON line on stderr (`GIONG-E0029`) and `Handle::stuck_waits()`, which
  returns the last 32 as `observe::StuckWait`. Off, no measured operation takes 1% more
  instructions; on, a TCP echo takes 6 to 8% more, and a wait that queues about 700 instructions
  ([#1138](https://github.com/giong-run/Giong/pull/1138)).
- **giong-mcp**: `overview` lists the wait guard's reports as `stuck_waits`, with a warning
  ([#1138](https://github.com/giong-run/Giong/pull/1138)).

### Changed

- **giong-http**: an HTTP/2 stream lets go of a piece of a streamed body as soon as it is in the
  connection's output, not when the next piece comes: a quiet event stream no longer keeps its last
  event in memory.
- **giong-cli**: words of npm, cargo, docker compose and Rails get the command that does the job
  here: `giong stop` names `giong dev stop` (it suggested `giong top`), `giong build`, `lint`,
  `logs`, `up` and `db:migrate` theirs, and `giong dev log` names `giong dev logs`. None of them
  runs anything. `giong doctor` names `giong env init` when the project has no `.env`.
- **giong-cli**: `giong bench <url>` warns when the service is a debug build that `giong dev` runs
  (`GIONG-E5077`), which answers fewer requests than the release build.
- **giong-cli**: a change that does not compile is told at once. `giong dev` said so, to the
  terminal, `giong dev status` and `giong dev wait`, only after the build that served had
  stopped: in the web template 346 ms after the save, 124 ms now, and with one request still open
  10.3 s, 0.13 s now. On Linux the port also refuses clients from that moment, where they
  waited in a queue nobody took from, and the next save builds without waiting either.
- **giong-cli**: a save while `giong dev` builds ends that build, with everything cargo started,
  and the newest files are built at once; the errors of a build older than the files are not
  shown. A build starts 10 ms after a save instead of 30 (macOS and Windows: 10 ms after the
  change is seen instead of 120), since it can be given up for the next one.
- **giong-cli**: on macOS `giong dev` and `giong dev wait` ask the system about processes
  themselves instead of starting `ps`, two for each of many looks a second, and `kill`. A giong of
  1.6.38 or older, such as the `giong mcp` that an editor still runs, does not see a `giong dev`
  of this version there: restart that one after the update.
- **giong-web**: `middleware::Jwt` remembers which tokens' signatures it verified, so a
  client's next request with the same token skips the signature check, and only that: dates,
  issuer and audience are checked on every request. On one core with 1,000 tokens in use,
  requests per second go from 12,300 to 121,300 with `ES256`, 16,700 to 122,800 with
  `EdDSA` and 27,700 to 94,000 with `RS256`, measured in
  `bench/results/web-jwt-remembered`. HMAC tokens are not remembered: checking one costs
  about what looking it up does. A `Jwt` and its clones keep hashes of at most 7,168 tokens
  on each worker, about 270 KiB when full. A token seen for the first time costs up to
  0.7 µs more, which is 2% to 3% with RSA and under 1% with the others.
- **giong-cli**: on macOS `giong dev` is told of a save by the system (FSEvents), as it is on
  Linux, and starts the build then. It looked at every file each 250 ms and waited for them to
  settle after that. What a build writes under `target`, and all else
  `giong dev` skips, costs no look at the files. The `watching` event says `"watch": "events"`
  there now, and `GIONG_DEV_WATCH=poll` still asks for polling.
- **giong-cli**: where `giong dev` polls (Windows, network file systems, `GIONG_DEV_WATCH=poll`)
  it looks as often as a look is cheap: every 50 ms in a small project, up to every 250 ms, as
  before, in a large one.
- **giong-cli**: when two changes in a row raise no file event, `giong dev` says so and polls from
  then on. Each save waited for the look at every file it makes every 2 s. (On macOS a file held
  open, such as a long download, does not count: the system tells of it when it is closed.)
- **giong-cli**: where the system tells of saves, `giong dev` still looks at every file from time to
  time in case it missed one: every 2 s, as before, and only every 5 s in a project so large that a
  look takes 50 ms.
- **giong**: macOS makes fewer system calls. A TCP message is received with one call instead
  of two, a new connection is accepted and registered with two instead of six, and an answer
  no longer raises an event when the peer acknowledges it. A busy worker that looks for
  events no longer sleeps up to 12 µs when there are none. Tasks that share a UDP socket ask
  an empty one once, not once each. `fs::read`, `fs::Root::read` and `fs::write` go to a
  blocking thread once for the whole file, not once a step. While short reads of an open file
  follow each other closely, the blocking thread waits a few microseconds for the next one
  before it sleeps.
- **giong-postgres**: statements that a transaction sends at the same moment as its first one
  (with a `join!`, say) travel with it and `BEGIN` in one request, if they were prepared before.
  When one of them fails, those after it fail with `Error::server_code()` `25P02`, as before, but
  `Error::db()` is `None` for them: the server skips them and sends no error of their own.
- **giong-postgres**: `Client::transaction()` no longer waits for the answer to `BEGIN`. It sends
  `BEGIN` at once (`now()` is still the time of the call) and the first statement travels right
  behind it: a transaction that starts with `query`, `execute` or `query_stream` takes one round
  trip less, and one that is a single `Transaction::commit_after` takes one in all. What moves for
  you: an error from `BEGIN`, such as a connection that was lost, now comes from the transaction's
  first statement (or from `commit`) instead of from `transaction()`. That statement has not run
  then, and everything sent in the transaction after it fails with the same error;
  `Error::server_code()` is the server's, as before. A transaction that starts with
  `batch_execute`, `copy_in` or `copy_out` still waits for `BEGIN`, there.
- **giong-http**: a connection whose streamed response waits for its producer, as an event
  stream does between events, keeps no read or write buffer, and its body is written from the
  connection's own future instead of a heap block. With 10,000 open `text/event-stream` responses
  over HTTP/1.1 one costs the server 1,359 bytes of resident memory instead of 9,991, and 1,265
  instead of 9,920 on epoll. With 1,500 connections on io_uring it is 4,110 instead of 12,810 over
  TLS, 3,711 instead of 7,657 over HTTP/2, and 6,261 instead of 10,199 over HTTP/2 with TLS
  (`bench/results/quiet-streams`). A response of four small pieces takes 2.2% fewer instructions
  (epoll: 0.3%), an event on an open stream as many as before.
- **giong-postgres**: of its free connections the pool uses the one that was used last, for
  `get` and for shared statements. A connection whose session was still being reset used to
  count as busy, so a task that ran one transaction after the other changed the connection,
  and with it the server process, for nearly every one. Connections that a quiet time has no
  use for are left alone now and reach the idle timeout.
  The other side of it: what is sent right after a task that made hundreds of temporary tables
  waits until the reset has dropped them, even if another connection is idle.
- **giong**: a scrape of `/metrics` asks Linux 6.2 and later for the number of open
  descriptors instead of listing them one by one, which held up a worker for longer the more
  connections the process had.
- **giong-cli**: `-h` is `--help` of `giong` and of every command, and `giong -V` is `giong
  --version`. They were refused, with the long form as the fix.
- **giong-cli**: `giong bench` refuses a project that takes no HTTP request before it builds it: a
  gRPC service, or one that listens nowhere, such as a queue of jobs. It built a release of either
  first, for a minute or more, and then said so. One that depends by path on a crate outside the
  workspace, which may listen, is still built and asked. `--path` measures one it takes for such a
  project.
- **giong**: taking a free `RwLock` for reading takes 68 instructions instead of 126, and a
  free `Semaphore` permit 132 instead of 158
  ([#1138](https://github.com/giong-run/Giong/pull/1138)).
- **giong**: Windows is faster. A TCP receive goes straight into a pool buffer instead
  of asking the socket, waiting and asking again; at most a quarter of a worker's
  buffers are lent this way, and an idle connection gives its buffer and its memory back
  within two seconds, or at once when the pool runs dry, so idle connections take no
  more memory than before. A busy worker looks for I/O every 61 polls instead of after
  every turn, as on epoll and kqueue. `fs::read` and `fs::write` move a file of up to 1
  MiB in one trip to a blocking thread instead of three.
- **giong-http**: On Windows, a worker keeps the read buffers of large requests while
  uploads follow one another, and gives them back a second after the last, or as soon as
  memory runs short. The system's heap handed each back at once, and every upload paid
  for its pages again.
- **giong-cli**: `giong dev` in a linked git worktree takes the next free port when the one in
  `.env` or `.env.example` is in use, and says which and by whom. The files name the same port in
  every worktree, so the second one was refused with `GIONG-E5014`: several branches, or several
  coding agents, can be started and served at once now without `--listen`, and `giong doctor` does
  not warn about that port there. An address from `--listen` or the environment, and a project
  that is not a worktree, are as before.

### Fixed

- **giong-cli**: what `giong ai init` writes for coding agents names documentation that is there.
  The skill sent them to a `references/` folder that only the zip of giong.run has, and then to
  the web, for whatever version is newest. It names the READMEs in cargo's registry, which are of
  the version the project uses, and `giong explain` for the error codes. `AGENTS.md` sends work
  that blocks or computes to `giong::spawn_blocking` and `giong::spawn_compute`, no longer to a
  thread and a channel of its own. The skill also says that the writes of one request go in one
  transaction, that a list of rows takes one statement (`WHERE id = ANY($1)`), not one per row, and
  that a request can arrive twice.
- **giong-cli**: `giong check` finds what the CI of a new project refuses first: code that
  `cargo fmt --check` would change is one warning for the whole project (`GIONG-E5078`), and `giong
  fix` formats it, in the packages that its cargo arguments choose. It said "No problems found" and
  the CI failed at its first step. A project in which most files differ, more than ten, is left as
  it is, whatever its CI runs: `giong fix` says so, and `cargo fmt` formats it on purpose.
- **giong-cli**: `giong check` reports the dependencies that need the Tokio runtime
  (`GIONG-E5004`) at their line in Cargo.toml. Its documentation said so, and only `giong doctor`
  did.
- **giong-cli**: `giong bench` without a URL measures `/health`, or `/` where that does not answer
  with success. It measured `/`, which a new project answers with 404. Where neither does, it stops
  and sends no load to a route that nobody named; it names the GET routes to choose from with
  `--path` where the service's giong-mcp lists them (not on Windows). A path the service refuses
  now ends the run before any load. A name in the URL that stands for several addresses, as
  `localhost` does, is tried until one takes a connection: on macOS `http://localhost:8080/` failed
  for a service on 127.0.0.1.
- **giong-cli**: `giong bench` starts the service on a port that the system does not give to other
  programs by itself. One of them could take it first, and the run ended with `Address already in
  use`.
- **giong-cli**: `giong db reset --yes` works for SQLite without the `sqlite3` program. It moves what
  is in the project's database file aside, under a name with the time in it, and deletes nothing; it
  no longer drops the tables. A running `giong dev` stops the service for it and starts it again on
  the empty database. The reset is refused while another program reads or writes the file, or has it
  open in WAL mode or on Windows.
- **giong-cli**: after `giong db up`, `migrate` or `reset`, `giong dev` starts a service again that
  had failed to start. It waited for a save of a source file that had nothing wrong.
- **giong-cli**: a word too many after an action of `giong db`, such as `giong db reset --yes api`,
  is refused before anything is done. The database was emptied first, and the error came after.
- **giong-cli**: `giong dev` started again right after Ctrl-C, or after the runner was killed, was
  refused with `GIONG-E5014` because the service it had just stopped still held the port. It waits
  for that service now, and after a second tells it to end (nobody had on macOS, nor a service
  built without giong): it serves 0.46 s after the Ctrl-C.
- **giong-cli**: a `SIGTERM` that ends `giong dev`, as an editor or a script sends it, ends its
  service too. On macOS, and for a service built without giong, the service stayed and kept the
  port.
- **giong-cli**: `giong dev status`, `wait`, `stop` and `logs` run inside a git submodule find the
  `giong dev` of the project around it, whose service is built from the submodule's files too.
- **giong-cli**: `giong dev` watches the packages outside the project that the service is built
  from by path (path dependencies and `[patch]` entries with a path). A save there was not seen,
  and `giong dev wait` said that the files as they are now serve while the old code answered.
- **giong-cli**: in a workspace, `giong dev`, `giong test`, `giong env`, `giong db`,
  `giong doctor` and `giong bench` read the member's own `.env` and `.env.example` besides the
  root's, and the member's values win. `giong dev` read only the root's, so a `LISTEN` or a
  database of the member did not count.
- **giong-cli**: `giong routes`, `giong top`, `giong record` and `giong openapi` find the running
  service from the directory of a workspace member, where they said that none runs (`GIONG-E5057`,
  `GIONG-E5065`).
- **giong-cli**: `giong dev --background` that asks for another binary, `--release`, address or
  number of workers than the one that runs is an error (`GIONG-E5022`) with the commands to run. It
  said that giong dev already runs and exited with 0, while the other service answered.
- **giong-cli**: a `LISTEN` changed in `.env` moves the service that `giong dev` runs. It
  restarted on the old address and called that the new files.
- **giong-cli**: `giong dev` builds incrementally when `CI` is set, as the shell of a coding agent
  may have it. Cargo 1.99 and later turn that off, so every save compiled the whole crate.
  `giong test` does the same where `giong dev` runs or ran, so that each takes what the other
  compiled.
- **giong-cli**: on Linux and macOS no `.giong` directory of another user, in `/tmp` for example, is
  taken for the project's when a command looks for the running `giong dev` above the directory it is
  said in. When that user left a `Cargo.toml` beside it, so that cargo takes the directory for a part
  of that project, `giong dev` and its words fail with `GIONG-E5001`. In a project that several users
  share they work in its root, unless everyone may write there.
- **giong-cli**: `giong dev status`, `wait`, `logs` and `stop` said in a git worktree inside the
  project, such as the `.claude/worktrees/<name>` a coding agent makes, are about that worktree.
  With nothing running there they answered for the main checkout, so `stop` stopped the wrong
  service. A save in such a worktree no longer rebuilds the main checkout's service either; a
  submodule is still watched.
- **giong-cli**: `giong dev` stops the service and leaves three seconds after its project's
  directory was deleted or moved. It kept running, and the service kept its port, with no
  `giong dev stop` that could name it.
- **giong-cli**: when `giong dev` of another project holds the port, `GIONG-E5014` suggests
  another port for this one first, no longer `giong dev stop --all`, which stops services someone
  else started. `giong ai init` and the skill tell agents the same: one `giong dev` per checkout.
  New projects keep `.claude/worktrees/` out of git.
- **giong-cli**: `giong dev status`, `giong dev wait` and the MCP server hold the cause of what went
  wrong, so that nobody needs a second command for it. A failed build comes with the compiler's
  text of its first errors in `failure.detail`, and with the place of each in the new
  `failure.errors`; it was only the place and the title. A failed start with a code of Gióng's own,
  such as a migration that was changed after it ran (`GIONG-E5043`), is reported with that code and
  its fix, not as `GIONG-E5017`. A service that is killed, or that ends on an error, is no longer
  said to have ended on a panic that it caught long before.
- **giong-cli**: `recent_errors` of `giong dev status` has the requests that were answered with a
  `5xx`, with the cause from the service's log, the method, the path, the route and the status. It
  had the panics only, so a query with a misspelt column left nothing there.
- **giong-cli**: `recent_errors` keeps to the newest build. After a start that failed it listed the
  panics of the build before, which had nothing to do with it. A panic of `assert_eq!` in a handler
  is no longer listed twice, and `giong dev --once` prints the compiler's text once.
- **giong-cli**: the terminal of `giong dev` shows what cargo said when a build failed before the
  compiler ran, such as a build script that could not find `protoc`. It only said that the build
  had failed.
- **giong-cli**: `giong dev status`, `giong dev wait` and `giong dev --background` said now and then
  that the service had stopped (`GIONG-E5017`, without a reason) when it had just made room for the
  next build: they read `.giong/dev.json` first and looked at the processes it names a moment
  later. They read it again now, and give the reason when a service ended by itself in that moment.
- **giong-cli**: on Windows `giong dev`, `giong dev status`, `wait` and `stop` ask the system itself
  which process runs. They started `tasklist` for each such question, several times in one command,
  and took no answer for a service that has stopped.
- **giong-http**: at `Server::max_connections`, a connection that is asked to make room and just
  then receives a request no longer keeps the server from asking another idle one while it serves
  that request. With a long answer, an event stream say, new clients waited for its end.
- **giong**: a worker gives the memory of a burst of tasks back after a quiet second also
  when the tasks were aborted, by `JoinHandle::abort` or a dropped `TaskGroup`.
- **giong**: with `Builder::balance_by_cpu_time`, a saturated worker no longer looks idle for a
  few milliseconds, and gets new connections, when the thread that measures how busy the
  workers are loses its core in the middle of it, as happens on a crowded machine.
- **giong**: `bind` on Linux: when the process already holds the port on another IP address, an
  address of it that another process (of the same user) shares is refused with `AddrInUse`, as
  the first one is. The two processes were left to split the connections or datagrams.
- **giong**: `mpsc::bounded` with thousands of senders waiting for room no longer searches
  the line for each one that gives up or gets its turn, with the channel locked: the work
  for a crowd of them grew with the square of their number.
- **giong**: `sync::broadcast::Sender::send` with more than 32 waiting receivers no longer
  wakes a receiver again that took the value and waits for the next one: with receivers on
  other threads that came back quickly enough, one send could go on for as long as they did.
- **giong**: `process`: a child that still runs when its runtime ends no longer leaves its pidfd
  open in the process.
- **giong**: `UnixDatagram::recv_from` no longer fails with `GIONG-E0017`, and loses the message,
  when a sender adds descriptors to it: they are closed, as with `recv`, and the message
  arrives.
- **giong**: a lookup of a name with a trailing dot, which is absolute, no longer gets the answer
  the search list gave the same name without the dot (from the cache or from a lookup under
  way), nor the other way round.
- **giong**: lookups given up while they wait for another lookup of the same name no longer
  leave memory behind until that one ends.
- **giong**: when the query for one address family fails (`SERVFAIL`, a timeout) and the
  other one has addresses, they are cached for 30 seconds at most, as when a query goes
  unanswered. They were kept for their full TTL, up to 5 minutes, hiding the other family.
- **giong**: a runtime on epoll or kqueue that ends while file operations are still running
  waits for them for up to a second again, as documented, and frees its memory. With a wake-up
  from another thread pending, or many operations reporting one by one, it gave up at once and
  leaked the worker's memory.
- **giong**: a `task::Scope` whose deadline is more than 584 years away
  (`with_timeout(Duration::from_secs(1 << 60))`, for "never") no longer cuts and restarts
  every operation under it in a loop on io_uring.
- **giong-gateway**: a request that came while an engine stopped, for being idle, was answered with
  503 (`GIONG-E4412`, "another program listens on its port") where the engine is built on
  io_uring: the kernel keeps its listener for some milliseconds after the process has exited. A start
  waits up to a second for the port now.
- **giong-http**: the flag that queues a woken HTTP/2 stream is cleared with a swap, so that
  the memory model guarantees that a wake-up from another thread is seen. No lost wake-up
  was observed there; the same plain store did lose some in `giong::task::Scope`.
- **giong**: several `IpcListener::accept` at once: a handshake that ends wakes one that still
  waits. When the one that had looked last was dropped, or two handshakes ended together,
  the others could wait for good beside a channel ready to be taken. So could the last of
  several, for the next connection, when 64 handshakes had been under way at once and the
  others had ended or been dropped since.
- **giong**: `ipc::connect` that fails because the process is out of descriptors no longer leaves
  the channel's memory mapped (up to 2 GiB of address space each time).
- **giong**: two processes that bind the same port at the same moment no longer both get it.
  On Linux `TcpListener::bind` let both listen when each bound the port before the other
  listened, and the kernel then gave each a share of the other's connections: a service
  started twice at once came up twice, and in tests a connection to a listener on port 0 could
  go to another process that bound that port by its number, so that `accept` waited for ever.
  One of the two has the port now; the other gets `AddrInUse`, or another port if it asked for
  port 0.
- **giong**: the stage that `Handle::memory` tells never comes with figures older than those
  that led to it. A call at the moment the memory thread published a reading could return
  `Refuse` with the use and limit of the reading before, at the very first one with
  `used: 0` ([#1215](https://github.com/giong-run/giong/issues/1215)).
- **giong-mysql**: a statement of a transaction that is given up (its future dropped, by a
  timeout say) before it was sent stops the commit too: while it is being prepared, while it
  waits for its turn at the server's `max_prepared_stmt_count`, or while the client asks the
  server whether an error ended the transaction. Until now the transaction could be committed
  without it, but only where the connection had not run that statement before.
- **giong**: every task that waits in one `oneshot::Sender::closed` is woken when the
  receiver goes, not only the one that began to wait last.
- **giong-postgres**, **giong-mysql**, **giong-redis**: a statement that waits for one of the
  pool's connections no longer fails with `GIONG-E3009`, `GIONG-E3109` or `GIONG-E3209`
  although connections come back all the time. A task that called `Pool::get`
  (`Pool::take` in giong-redis) again as soon as it gave its connection back took the same
  one before the statement had its turn, over and over; now what waited goes first. With a
  `max_size` of 1, or as many such tasks as connections, the statement waited until its
  timeout
  ([#1253](https://github.com/giong-run/Giong/issues/1253)).
- **giong**: on io_uring, streams that waited long before their data came no longer make the
  first uploads and datagrams of a worker get their receive buffers one at a time: buffers
  read and given back long ago were counted as held.
- **giong**: on io_uring, `recv` and `recv_from` no longer wait for ever when the receive
  buffers they need were filled, in the same turn of the event loop, with data that no task
  reads: they move that data out of the pool one turn later and go on.
- **giong**: sockets closed while they wait for a receive buffer (a timeout, a task aborted)
  no longer leave an entry and their task's memory behind until a buffer comes back.
- **giong-postgres**: a statement of a transaction that is given up (its future dropped, by a
  timeout say) while it is still being prepared stops the commit too, as the documentation of
  `Transaction` says. Until now the transaction could be committed without it, but only where the
  connection had not run that statement before. The same goes for one that waits for the answer to
  `BEGIN`, and for a `query_stream`, `copy_in` or `copy_out` given up before it began.
- **giong-postgres**: tasks that wait for room on a pool's shared connections are served in
  the order they came. When one gave up (a timeout), others lost their place, and a wake-up
  could go to a task that was gone while another went on waiting for room that was there. This
  queue forms only once 1,024 statements are on every connection.
- **giong-web**: the page of `GIONG-E1209` and the documentation of `Timeout` no longer say
  that a query is cancelled when its handler is dropped. The statement still runs on the
  server, and its connection stays in use.
- **giong-postgres**: when the reset of a session that came back to a pool failed (it ran into
  the statement timeout with hundreds of temporary tables to drop, or somebody cancelled it),
  the statements sent right behind it failed with `ErrorKind::Closed`, but had run all the same,
  and in the session of the task before: with its `SET ROLE`, its settings and its temporary
  tables. The server now ends the session at such an error and runs nothing after it, and the
  reset has 30 s, whatever `Config::statement_timeout` is. Only what stops the reset in its
  first microseconds does not end the session: the error then says that those statements may
  have run. After a task that used `SET`, `set_config`, `DO` or `CALL`, its role and settings are
  reset by a request of their own first, so that it takes two such errors in a row for them to
  run under those.
- **giong-postgres**: when the server ends a session with an error while statements are in
  flight, those sent after the one that got the error fail with the server's reason too
  (`Error::server_code()` and `Error::db()`), as they did when nothing was in flight, and not
  only with "the server closed the connection". So do those that could not be sent any more,
  which failed with "writing to the server failed" when the client had not yet read the reason.
- **giong-postgres**: a `Transaction` on a connection of a pool that is dropped without a
  `commit` is rolled back once. The pool sent a second `ROLLBACK` when the connection came
  back at once, and the server logged "there is no transaction in progress" for it.
- **giong-postgres**: a statement no longer fails with the error of a preparation of the same
  statement that the task before gave up, in a session or a transaction that is over (a relation
  not found with that task's `search_path`, say). In a new transaction, `commit` could succeed
  after such an error, because the server knew of none.
- **giong-redis**: `Watch::exec` given up, or timed out, while it still waited for room to be sent
  (16 MiB of commands were waiting to be written) ends the watch with `UNWATCH`. The keys stayed
  watched, and a later transaction on that connection did not run if one of them had changed.
- `giong::sandbox::report()` no longer says that connect filters (`unstable-grants`) are applied on a
  worker of the epoll driver, which connects with `connect(2)`, nor on new rings when the effect
  manifest came with a later runtime of the process: the filter is then added.
- `giong::sandbox::report()` says so when new rings do not have the open filters of a second
  runtime's `FileAccess::ReadOnly`, because the first one allowed more.
- **giong**: a `task::Scope` cancelled before its first `run` was polled stays cancelled:
  that run starts nothing and returns `GIONG-E0025`. The cancel used to be forgotten.
- **giong**: a `task::Scope` no longer sleeps through a wake-up from another thread. The
  flag that says "this member is queued already" was cleared with a plain store before the
  member was polled, so a wake-up at that very moment could find it still set and leave,
  while the poll read the state from before it. It took a future that waits on lock-free
  state: for the body of a scope, 34 of 300,000 such wake-ups were lost on x86, now none.
  `TaskGroup` shares the flag and the fix.
- **giong**: a `giong::signal` listener is woken even when a storm of another signal had
  filled the pipe between the signal handler and giong: the delivery was counted, but the
  listener slept until the same signal came once more.
- **giong-http**: under gVisor (GKE Sandbox and others), `write_timeout` cut off clients that read
  slowly but all the time, over HTTPS nearly always and over plain HTTP now and then: gVisor does
  not say how much a client has taken, and reports room in the socket only once some 2 MB have
  gone. The server now counts what a waiting write sends each time it looks
  ([#1242](https://github.com/giong-run/Giong/issues/1242)). The same goes for macOS.
- **giong**: a panic in the destructor of something captured by work that never started
  (`Handle::spawn_on`, `spawn_balanced`, `spawn_blocking`, `spawn_compute`) no longer cuts
  the end of the runtime short, which left the thread unable to start another runtime and
  other handles waiting, or ended the process.
- **giong-tls** (`unstable-handoff`): a stream that `TlsStream::detach` gives back because its peer
  has ended its side can be used again. Receiving from it failed an assertion in debug builds,
  and with `unstable-grants` it had forgotten where it goes.
- **giong**: channels, `Semaphore`, `Mutex`, `RwLock`, `Notify`, `Scope`, signal listeners
  and timers let go of a waker only after their own lock. Under an executor whose waker owns
  its task, dropping one inside it could deadlock, panic, or leave a timer behind.
- **giong-http**: a streamed request over HTTP/3 whose server answered before the first piece of
  its body lost that body: the client reset the stream, `RequestBody::send` failed and the
  response was cut. An exchange in which the server speaks first failed each time.
- **giong-http**: the HTTP/3 client reads the response while it writes a body held in memory
  (`RequestBuilder::body`), as over HTTP/2. With a server that answers while it reads, an echo for
  one, each waited for the other once the windows were full, until a timeout, and other requests
  of the connection could wait with them. `send` still returns once the body is out.
  `send_streaming` returns with the head of the response now, and the last `chunk` waits for the
  body: a response dropped before its end, also one without a body, cancels what is left of it.
- **giong-http**: a server that answers an HTTP/3 request whole, and neither reads the rest of its
  body nor says so, no longer holds that body for good. Each is let go once the server has taken
  nothing of it for five seconds, or up to a minute while the connection is busy. `send` returns
  the answer then, not a timeout, and also if the connection is lost before the rest of the body
  is out. For a streamed body whose response was dropped,
  `RequestBody::send` fails: it waited for as long as the connection lasted, and a few such bodies
  took the window from all other requests.
- **giong-http**: a streamed HTTP/3 request body ends as soon as its response fails or times out,
  not only when the program drops the `StreamingResponse`.
- **giong-http**: an HTTP/3 server that stops a streamed request body (`STOP_SENDING`) and says
  nothing more no longer costs the whole timeout: a request it rejected unprocessed is sent again
  at once if nothing of the body was taken, and after another error code the client waits five
  seconds for an answer. A request with its body in memory failed at once after such a code, and
  the answer, a 413 for one, was thrown away: it waits those five seconds too.
- **giong-http**: an HTTP/3 client with `ClientBuilder::qpack_table_size` and early data
  acknowledges the server's QPACK insertions also after the server refused that data. A request
  given up in it had ended the stream the client says this on, for as long as the connection
  lasted, or was reported as a later request, which has its stream's number now.
- **giong-http**: an HTTP/3 server with `Server::qpack_table_size` tells the client's encoder of
  every request it does not read to its end (reset, answered early, refused), not only of those
  whose headers are too large or wait too long. The encoder kept what such a request may refer to
  in the table for as long as the connection lasted.
- **giong-http**: an HTTP/3 server with `Server::qpack_table_size` lets go of requests that ran
  into their time limit while their headers waited for the peer's QPACK table. The memory of each
  one's task was kept until the peer added to the table or the connection ended: 16 more every
  30 seconds from a client that never does. Off by default, as the setting is.
- **giong-http**: at `Server::max_connections`, a hand-over that waits for a free place
  (`Server::handoff_path`, feature `unstable-handoff`) and the accept loop no longer take each
  other's wake-up: one of the two could wait on although places had come free.
- **giong-http**: connections handed over on a deploy (`Server::handoff_path`, feature
  `unstable-handoff`) are spread evenly over the workers of the new process. All of them used to
  end on one worker after a deploy or two and stay there, whatever the number of workers. Past
  `Server::max_connections` on that worker, connections went unanswered and the old process
  waited for its time limit, although the other workers had room.
- **giong-http**: several tasks that read clones of one `BodyStream`, or share one `BodySender`
  (events, and a heartbeat between them), are all woken. Only the last one to wait was: another
  could wait for ever, even after the body ended or the client went away.
- **giong-http**: a client that speaks HTTP/2 with prior knowledge may connect and send its first
  bytes later than `Server::park_idle_after` (1 s by default), as a pool that opens connections
  ahead does. It was answered `505` and closed.
- **giong-http**: over HTTP/2, a handler that is ready to go on each time it is polled (one that
  computes in slices with `giong::yield_now` between them) no longer holds up the rest of its
  connection until it answers: finished answers, frames received, timeouts and the shutdown.
- **giong-http**: requests of the client that wait for room on an HTTP/2 connection go out as soon
  as the server's SETTINGS allow more streams than the 100 assumed at first. They waited until one
  of the first 100 ended, for ever if those were long-lived streams.
- **giong-http**: over HTTP/2, the end of a streamed response body and its trailers no longer wait
  for the connection's flow-control window behind the data of other streams. A client that left
  that window used up got neither, and the finished response was reset after `write_timeout`.
- **giong-http**: over HTTP/2, a client that goes away while a streamed response has nothing to
  send (a quiet event stream) is noticed after about twice `Server::write_timeout`, and
  `BodySender::closed` returns. The connection, its place under `max_connections` and the producer
  were held until the next piece, for ever if none came.
- **giong-cli**: a file saved in nested directories made a moment before is built at once. A
  directory made in one that `giong dev` did not watch yet was found only by the look every 2 s.
- **giong**: on macOS a read of a named pipe (`fs::read`, `File::read_at`) could wait forever:
  the system does not report that the last writer has gone, nor what a writer adds in the
  middle of a long write. The read now also looks on a timer.
- **giong**: `File::read_at` and `File::write_at` with more than 2 GiB failed with `EINVAL`
  on macOS; they now transfer part of it, as on Linux.
- **giong-http**: several tasks may send pieces of one streamed body at once
  (`BodySender::send`). Before, only the last of those waiting for room was woken, and the
  others waited for good ([#1153](https://github.com/giong-run/Giong/pull/1153)).
- **giong-cli**: a project from `giong new` passes the format step of its own CI whatever its
  name. The templates' import order and line breaks fitted some names only: `giong new api`,
  the README's example, failed `cargo fmt --check` from its first commit. `giong new` now
  formats what it writes with the project's own rustfmt.
- **giong-cli**: a project from `giong new` can be copied or moved with its `target/`. The copy
  went on embedding the migrations of the project it was copied from and left out its own new
  ones without a word, and a moved project did not build. A project made before this keeps its
  old `build.rs`: take the new one from
  [examples/rest-api](https://github.com/giong-run/Giong/blob/main/examples/rest-api/build.rs).
- **giong**: receives that wait for a buffer while readers hold the whole pool no longer
  search the list of those that wait each time they are woken: 800 sockets that wait and are
  served one buffer at a time take 166 million instructions instead of 608 million.
- **giong-quic**: a `RecvStream` the peer reset says so each time it is read. The second read
  returned `None`, the end of a whole stream.
- **giong-quic**: a client endpoint bound to `[::]` connects to an IPv4 server (Linux and macOS).
  The answers come from the address mapped into IPv6 (`::ffff:192.0.2.1`), which the client took
  for a stranger's, so the handshake timed out. An endpoint whose socket cannot send to the
  server's address (bound to IPv4 with an IPv6 server, or to one IPv6 address with an IPv4
  server) refuses it at once with `GIONG-E3602`, instead of after the same timeout.
- **giong-quic**: several tasks may wait in `Endpoint::accept` on the default engine. Only the last of them was woken.
- **giong-quic**: `TransportConfig::idle_timeout(Duration::ZERO)` is no idle timeout on the
  default engine, as in RFC 9000. A server with it answered nobody. Nor did one with less than a
  millisecond, which is a millisecond now.
- **giong-quic**: `TransportConfig::keep_alive` with an interval too long for the clock
  (`Duration::MAX`) is no keep-alive. The first packet panicked. An interval of zero is none
  either: it sent packets without a pause.
- **giong-quic**: `SendStream::acknowledged` after `reset` waits for the acknowledgement of the
  reset where the peer had stopped the stream before, on the default engine. It returned the
  peer's stop as an error.
- **giong-quic**: `ServerConfig::new` and `ClientConfig::new` (`unstable-rustls`) refuse a rustls
  configuration that allows only TLS 1.2, with `GIONG-E3601` as documented. It was taken, and
  the first connection panicked.
- **giong-quic**: writing to or finishing a `SendStream` that is over says that the stream is
  closed, not that the connection was lost, on the default engine. The code is still
  `GIONG-E3603`.
- **giong-quic**: a connect ends with an error at once where the address token of a Retry packet,
  which anybody who sees the client's first packet can make, leaves no room for the handshake.
  On the default engine it hung for good, unless the application had put a time limit on it. A
  server's token for later connections is not kept if it is that long (more than 512 bytes).
- **giong-quic**: tasks that wait again and again under a time limit, in turns with one another,
  leave nothing behind on the default engine. In `Connection::accept_bi`, `accept_uni`,
  `open_bi`, `flushed` and the like each new try added an entry until the event came or the
  connection ended.
- **giong-quic**: tasks that gave up waiting (a time limit around `Connection::open_bi`,
  `accept_bi`, `Endpoint::accept` and the like) and ended are let go. Each was kept, its memory
  with it, until what it had waited for came: with a peer that lets no stream be opened, 2,000
  small tasks held 760 KB more each time.
- **giong-quic**: what a closed connection still had to send is freed after five seconds at most
  once nothing holds the connection, on the default engine. It was kept for a time the client
  chooses: 4.2 MB for 49 seconds, measured with an answer of 4 MiB to a client that closed and
  had said that its acknowledgements may take 16 seconds.
- **giong-http**: an HTTP/3 client's connection survives requests whose body the server does not
  take. An answer that came while the body was still being sent, such as 413, cost a stream of
  the connection for good: after 100 of them every request to that server ran into its timeout,
  until the connection was idle for 30 seconds. On the default engine.
- **giong-quic**: `SendStream::finish` on a stream the peer has stopped, which fails with the
  peer's code, abandons the stream (RFC 9000, section 3.5), on the default engine. Nothing was
  sent for it, not even when it was dropped: the peer never got the stream's place back, and
  `Connection::flushed` never ended.
- **giong-quic**: `SendStream::acknowledged` returns `Ok` for a stream that was acknowledged
  before the connection ended, on the default engine. It returned the end of the connection.
- **giong-quic**: a peer at its limit of open streams hears of each place that comes free, on the
  default engine. With a limit of eight or more (the default is 100) it was told only once more
  than an eighth of the places were free, so that one with 88 long-lived streams open could wait
  for good while 12 places were free.
- **giong-quic**: `Connection::accept_bi` and `accept_uni` hand over the streams that came before
  the peer closed the connection or went silent, and only then report its end. A peer that
  waited until its stream was acknowledged and then closed could have the whole stream lost.
- **giong-quic**: an endpoint keeps at most 64 send buffers for reuse, on the default engine. It
  kept as many as its busiest moment had needed (4.6 MB after 1 MiB each to 200 connections).
- **giong-quic**: a stream the peer has finished and this side drops unread gives its place back
  at once, on the default engine. The peer heard of it with its next packet, and one that waited
  for the place with nothing else to send waited for good.
- **giong-quic**: `SendStream::stopped` and `finish` give the peer's code for a stream that this
  side reset after the peer had stopped it, on the default engine. Once the reset was
  acknowledged they said that the stream was closed.
- **giong-quic**: a `write` that waits for room in the connection's window hears that the peer
  has stopped its stream, on the default engine. With the window full of other streams' data it
  waited until some of that was read.
- **giong-quic**: `SendStream::stopped` on a stream this side has reset ends once the reset is
  acknowledged, and a write to such a stream fails at once though the connection's window is
  full, on the default engine. Both waited until the connection ended.
- **giong-quic**: a server with early data refuses that of a client whose ticket is from before
  one of its limits (`TransportConfig::windows`, `max_streams`) went down. It took the early
  data, and the client ended the connection (RFC 9000, section 7.4.1). This happened where two
  endpoints with different limits come from clones of one `ServerConfig`, or with a session
  store that outlives the process; with such a store every client goes through one full
  handshake after this update, too, and gets a new ticket.
- **giong-redis** (`sentinel`): a pool also sees a failover from before its subscription to
  `+switch-master` stood, which no event tells of: after its first connection was opened, or while
  it went from a sentinel that was lost to the next. It asks the sentinel where the primary is once
  the subscription is confirmed, and follows the answer. If the `config-epoch` says that this
  sentinel has not heard of the last failover, its answer is not followed, and the pool listens to it
  only until it finds one that has (sentinels with an ACL have to allow `SENTINEL MASTER` for that).
  Until now the pool stayed with the old primary, whose writes were lost, until the sentinels had
  made that one a replica.
- **giong-redis** (`sentinel`): a connection that a pool opens after a failover asks first the
  sentinel that told the pool of it. It asked the one that had answered the last connection, which
  could be another one that had not heard of the failover yet: the pool then went back to the old
  primary, and stayed there.
- **giong-redis** (`sentinel`): an event about a primary that the pool already goes to no longer
  costs it its connections.
- **giong-redis** (`sentinel`): a sentinel that ends each subscription as soon as it stands is asked
  again after a pause that grows from 25 ms to 5 s. It was asked in a loop, hundreds of times a
  second.
- **giong-redis** (`sentinel`): a pool also follows the failover of a master whose name has a space
  in it. Until now it took the event for one of another master.
- **giong**, **giong-http**: a server started after `giong::sandbox::seal`, as a sealed
  giong-gateway does, now refuses new connections when memory runs out
  (`Server::min_free_memory`), and its default `max_buffered_request_bytes` goes by the
  container's memory limit. The sealed sandbox kept it from opening the files that say how
  much memory is left, so it took connections until the kernel killed it. `seal` now opens
  them, for reading only, before it seals.
- **giong**: `/metrics` (`metrics::Registry::with_runtime`) keeps the process families, such
  as `process_resident_memory_bytes` and `process_open_fds`, after `giong::sandbox::seal`
  with `FileAccess::None`. The sealed sandbox kept giong from opening the files they are read
  from: before Linux 7.0 all but `process_max_fds` went missing, on later kernels
  `process_start_time_seconds`.
- **giong-mcp**: the `overview` tool keeps the process's figures and limits after such a
  seal, when the server was started before it, and says so when it was started too late.
  They were `null`, all of them before Linux 7.0. `workers_from` now comes from the runtime
  and is right in a sealed process and for a server started from a pinned worker, where it
  said `set`. `open_fds` no longer counts the descriptor opened to count them.
- **giong-cli**: where the service binds its port by itself (on Windows, or with a giong older
  than 1.5), `giong dev` says `ready` for its own service only. Another `giong dev`'s service
  that was first at the port was taken for it. The port is in use then (`GIONG-E5014`), and so
  is one that Windows refuses with `os error 10013`.

### Security

- A service whose sandbox allows less than that of the process that started it kept what that
  process was allowed, on Linux 7.0 or newer, while `giong::sandbox::report()` said `Applied` for
  its own: with `FileAccess::ReadOnly` under a `FileAccess::ReadWrite` parent, a new io_uring could
  open files for writing, and it and the workers' own could delete and rename files and create
  directories. Code that took over such a service could use that, if the service had not called
  `seal()`. The kernel lets no process replace what it inherited, so giong now adds a filter for
  every operation its own sandbox does not allow. The workers' rings of a second runtime of one
  process (`Sandbox::best_effort()`) that allows less than the first had the same fault. What giong's
  own functions refuse was refused before too, and nothing else was affected. Since 1.6.0.
- **giong-quic**, **giong-http** (HTTP/3 servers), on the default QUIC engine: a client cannot
  have the server flood other addresses any more. It needed a connection of its own, or in the
  third case only a first packet, and a network that lets it forge source addresses (RFC 9000,
  section 8.1, allows a server to send three times what came from an address that has not
  answered):
  - The server sent 2,526 bytes to each address a packet of the client's named as its source, for
    as little as 33 bytes: 5,000 packets with 5,000 forged sources drew 12.6 MB. It also kept 391
    bytes of memory for each packet, without a limit, as long as the client acknowledged nothing.
    A client is now followed to eight addresses in a row from which it does not answer, and to
    one more each second, and each gets one datagram (1,200 to 1,452 bytes) at first, or three
    times what came from it.
  - A packet that only asks for an answer (PATH_CHALLENGE) drew 1,200 bytes for 35, to any number
    of addresses. The answer now goes only where at least 400 came from.
  - What a client sent from its own address raised the limit for the one it had forged: 7,400 bytes
    went to it for 1,200 at the start of a connection, 13,200 for 1,516 later, and more for more.
    Only what came from an address counts for it now.

  A client that answers, as each one does after a change of its network or port, is followed as
  before, but never from another machine to a loopback address, where a program of this one
  listens. One whose packets go out by several addresses in turns is answered at one of them while
  it changes more often than answers take, and all that it sends is read. Affected: servers since
  1.3.0.
- **giong**: `IpcListener`: a client that handed over blocking eventfds, already full, stopped the
  worker thread that woke it, and every task on it. The listener makes them non-blocking when
  the channel opens. The flag belongs to the open file, which the client shares, so a client can
  still clear it later: let only processes you trust connect to the socket.
- **giong**: a process sealed with `sandbox::Network::None` can no longer send to other Unix
  datagram sockets of the machine (the system log's, systemd's notifications) by way of
  `socketpair(2)`: `giong::sandbox::seal` refused new sockets and forgot pairs of them, and
  `sendto` on a pair of datagram sockets takes any address. Where Landlock knows Unix
  sockets by path (its ABI 9), it refused that already. With `Network::Connect` a pair is now
  held to the same families and types as a socket. A pair of streams (`UnixStream::pair`) can
  still be made. The self-proof tries a pair too.
- **giong-tls** (`unstable-handoff`): `TlsStream::detach` no longer frees copies of the
  connection's keys and traffic secrets without zeroing them first: its check wrote them to a
  buffer it threw away, and the state's own buffer grew after they were in it.

## [1.6.38] - 2026-12-25

This release closes four security holes: take it soon if you serve HTTP/2 or HTTP/3, or use the
`Cluster` of `giong-redis`. Over HTTP/2, in every release since 1.0.0, 16 KiB of request trailers
could cost a worker up to 40 ms, so about 400 KB/s from one client kept it busy; it takes 0.2 ms
now. Over HTTP/3, one UDP packet with a forged source address was enough for a request to count
as coming from that address, in every release since 1.3.0, so an allow list, `RateLimit` by
address or a log took the wrong one; now it counts only once the client has shown that it
receives there. Also since 1.3.0, a client that reset streams a handler had not read to the end
got their bytes back twice, and could so have one connection hold 180 MiB of unread data in the
server, where the limit is 8 MiB; over HTTP/3 this takes a handler that streams request bodies.
The Redis client followed a redirection to whatever address its text named, and sent the password
there, so whoever could have a script run on the client's connection could learn the password;
now it goes only to a node that the cluster itself lists. New is that a `giong-http` server gets
its own certificates: with the `acme` feature, off by default, it orders them from Let's Encrypt,
or any authority that speaks ACME, and renews them without a restart, for HTTP/1.1 and HTTP/2,
not for wildcard names or HTTP/3. CI tests it against Pebble, Let's Encrypt's own test authority;
it has not ordered from the production servers yet. A container's memory limit that changes while
the server runs, as when a Kubernetes pod is resized in place, now counts within a tenth of a
second; it was read once at the start, so a server whose limit was lowered went on taking work
until the kernel killed it. An idle HTTP/2 connection parks, as HTTP/1.1 ones do: with 8,000 of
them on io_uring each takes 613 bytes, process and kernel together, the socket itself not
counted, instead of 3,297, or 2,686 once it had been silent for half a minute (epoll: 731 instead
of 2,724). The price is CPU: about 20 µs more for a request that ends a pause of more than about
nine seconds, and 0.2% to 0.7% more instructions on a busy connection. An idle HTTP/3 connection
takes 33.2 KB instead of 35.6, and 16.1 KB instead of 30.8 on Gióng's own QUIC engine, which is
not the default. A `giong-quic` server whose 1,024 places for new connections are all taken turns
a client away for 5 to 7 µs of CPU time instead of 119 to 246. At such a server, forged source
addresses no longer hide who holds those places. The code a peer closes a QUIC connection with is
no longer lost when a stateless reset arrives right behind it. In a sandbox, a blocking socket
read with a timeout inside `spawn_blocking` no longer fails once with `Interrupted`. The build
store no longer skips a project now and then when its build directory is reached through a
symlink. Published comparisons that were not fair to the other side are measured again:
`giong-mysql` does 1.6 times the statements of mysql_async on one row by key, and 4 times those
of SQLx, not 5.1; `giong-postgres` 3.1 times those of tokio-postgres with a pool, not 3.3; and a
clean debug build takes 9.0 s against 12.3 for axum's, not 7.4 against 18.8. The rest is tests
and CI.

### Added

- **giong-http**: certificates that get and renew themselves, behind the `acme` feature (off by
  default). `acme::Acme` orders them from Let's Encrypt or any authority that speaks ACME (RFC
  8555), answers the authority's checks on port 443 beside ordinary clients (TLS-ALPN-01), and
  renews them when the authority says (ACME Renewal Information, RFC 9773), or with a third of
  their life left. No restart, no cron job, no port 80. Processes of one machine share a state
  directory and order once. A failure leaves the certificate in use, and is a coded line on
  stderr and in `acme::Renewer::status`. Let's Encrypt's certificates last 64 days from February
  2027 and 45 a year later; nothing has to change here for that. Not supported: wildcard names
  and HTTP/3.
- **giong**: the error codes `GIONG-E2040` to `GIONG-E2046`, for the above.

### Changed

- **giong-http**: an idle HTTP/3 connection takes 2.4 KB less memory (35.6 to 33.2 KB): one
  task reads the client's control and QPACK streams, where each had its own, and a request no
  longer wakes it.
- **giong-quic**: with the native engine (`unstable-native-quic`), an idle HTTP/3 connection
  takes 16 KB instead of 31: the TLS state goes once the client has its session tickets, and
  so do the packet number spaces of the handshake.
- **giong-http**: idle HTTP/2 connections of `Server::serve` and `Server::serve_tls` park, as
  HTTP/1.1 ones do. A second (`Server::park_idle_after`) after its last stream a connection ends its task and
  keeps its socket, its header tables and its flow-control windows. With
  8,000 idle connections one takes 613 bytes, process and kernel together, the socket itself not
  counted, instead of 3,297 (epoll: 731 instead of 2,724), and over TLS 1.8 KiB of the process instead of 3.7,
  unless all come within about a second, as after a restart: the process then holds about as much
  as before, or up to 0.5 MB more in all, until later connections use that memory. The client's
  next frame brings the connection back; at the idle timeout and at a shutdown it still gets its
  GOAWAY. The price is CPU after long pauses: about 20 µs more for a request that ends a pause of
  more than about 9 times `park_idle_after`. A connection that comes back sooner than that stays in
  its task from then on and costs what it did, and a busy one takes 0.2% to 0.7% more
  instructions. Not with `Server::rescue_after` (`bench/results/h2-park`).

### Fixed

- **Benchmarks**: published comparisons that were not fair to the other side are measured again,
  and every line that names another project was checked against its program, script and raw data
  ([docs/BENCHMARKS.md](docs/BENCHMARKS.md)).
  - *MySQL*: "5.1 times SQLx on one row by key, 3.7 times on 100 rows" was wrong. The benchmark gave
    mysql_async a pool that kept closing and reopening its connections, and left SQLx's ping before
    each statement on without saying so. giong-mysql does 1.6 and 1.8 times the statements of
    mysql_async, the faster of the two, and 4.0 and 2.8 times those of SQLx
    ([bench/results/mysql](bench/results/mysql/README.md)).
  - *PostgreSQL*, measured again with all pool sizes in one run: 3.1 and 2.0 times
    tokio-postgres with deadpool (were 3.3 and 2.5).
  - *Build time and size* (1.3.0: a clean debug build in 7.4 s against 18.8 s, a stripped binary of
    1.45 MB against 3.60 MB): axum's side also compiled brotli, zstd and all of Tokio. With the same
    work on both sides and giong-web 1.6.37 it is 9.0 s against 12.3 s, a release build takes about
    as long on both, and giong's binary is 5% larger.
  - *File reads* given as `tokio::fs` were `read_at` in `spawn_blocking`, Tokio's fastest way: 158k a
    second against giong's 1.21M; a `tokio::fs::File` reads 80k.
  - *Monoio on one core* was called tuned where it ran its default ring. Measured again with each
    of its three rings, it is level over 64 connections, and over 16 giong serves up to 10% fewer
    requests, more than the 4 to 6% stated ([bench/results/monoio-rings](bench/results/monoio-rings/README.md)).
  - *Pipelined requests to axum* measured a 40 ms delayed ACK, since axum leaves `TCP_NODELAY` off. With `TCP_NODELAY` set
    it answers 133.8k a second, not 18k (giong-http 1.80M).
  - `bench/mysql.sh` and `bench/postgres.sh` take `name:N`, so that pools of different sizes take turns
    in one run; `bench/run.sh` has `axum-nodelay`.
- **giong-http**: the design of handing live connections to the next process said that no other
  server does it. MOSN has passed established connections, TLS included, since 2020.
- **giong**: in a sandbox (`Builder::sandbox`, `GIONG_SANDBOX`), a blocking socket read with
  a timeout inside `spawn_blocking` no longer fails once with `Interrupted`. Every thread of
  the runtime opened and closed a small io_uring ring to ask what the kernel supports, and
  the kernel interrupted the thread when it freed the ring. The thread now asks without one
  ([#1157](https://github.com/giong-run/Giong/issues/1157)).
- **giong-cli**: the build store no longer skips a project now and then when its build
  directory is reached through a symlink, as everything in the temporary directory of macOS
  is. A lock that `giong` had just let go of could count as taken by someone else, because it
  was remembered under the other name of the same file
  ([#1160](https://github.com/giong-run/Giong/issues/1160)).
- **giong-quic**: a connection closed just before its worker or the machine stalls (for about
  80 ms on a fast path) still tells the peer the code and the reason. The time a closed
  connection waits was over by then, and it was dropped before it sent them: the peer saw a
  reset or a timeout.
- **giong**, **giong-http**: a container's memory limit that is changed while the server runs
  (a Kubernetes pod resized in place, `docker update --memory`) now counts.
  `Builder::memory_limit`, `Server::min_free_memory` and the default
  `max_buffered_request_bytes` read it once at the start before, so a server started in 512 MiB
  and lowered to 256 MiB went on taking work until the kernel killed it, and one that was given
  more memory went on refusing work as if it had not. They now follow the limit within a
  tenth of a second.
- **giong-http**: the pool of read buffers no longer keeps the small buffers that the first bytes of
  HTTP/2 connections came in, thousands of which held the memory around them, and no longer gives
  one to the next connection to read into.
- giong-quic: the code and reason that a peer closes a connection with are reported even when a
  stateless reset arrives right behind the close, as from a server that has already let go of the
  connection. With both read in one go, the error was `GIONG-E3603`, "reset by peer", and the
  peer's code was lost. The native engine never lost it.
- **giong-quic**, **giong-http**: a debug build of a QUIC or HTTP/3 server no longer panics when a
  client's address changes while an answer to it is under way, or when nothing comes back from the
  new one. The timer for lost packets was still set for the path before, and quinn-proto has a
  debug assertion against that. Release builds do not have the assertion.
- **giong-quic**: a peer at its limit of open streams hears at once that it may open another when
  the application drops one that was reset, unread. It heard with the next packet it sent, and
  waited for good if it had none to send.

### Security

- **giong-quic**, **giong-http**: `Connection::remote_addr`, and with it `Request::peer_addr`
  over HTTP/3, names an address only once the client has answered from it. A client moves to
  another address without a new connection (RFC 9000, section 9), and the address on its newest
  packet was taken for its own at once. That address can be forged, so a client that could
  send packets with a forged source address could have a request of its own handled as another
  address's: what decides or counts by address (an allow list, `RateLimit` by IP address, the
  access log) saw the wrong one. HTTP/3 servers since 1.3.0 are affected, HTTP/1.1 and HTTP/2
  are not. Update; there is no setting that avoids it.

  A client that does move is seen at its new address after about one round trip, and at its
  old one until then, or for as long as it does not answer. Requests in 0-RTT early data,
  which a server takes only if told to, still come before anything has proven their address.
- **giong-http**: a client could keep a worker busy with HTTP/2 request trailers, in every version
  since 1.0.0. Trailers that no handler reads were checked field by field with no limit, and one
  16 KiB block can name a 4 KB field of the header table 16,000 times: that took up to 40 ms of
  a worker (4 vCPU cloud VM), so any client that may open a connection, about 400 KB/s of it, could
  use one up. It takes 0.2 ms now: nothing is read past `Server::max_head_size`. No request is
  refused that was answered before: such trailers are dropped as ever, those past the limit
  unchecked, and trailers that a handler reads are refused past the limit as they were. HTTP/3 and
  the HTTP client share the code and have the same bound now (the client's is
  `ClientBuilder::max_head_size`).
- **giong-redis** (`cluster`): a `Cluster` follows a redirection (`MOVED`, `ASK`) only to a node
  that the cluster itself lists. It connected to any address in the text of one, and sent the
  password there, also when a script had made the text up (`redis.error_reply`), so whoever could
  have a script run on the client's connection could learn the password. Such a redirection now
  comes back as the server's error. The documentation of `Config::sentinels` says who can make the
  sentinels name another server.
- **giong-http**: the client's error for a URL it cannot use (E1101) also leaves out a password
  with `://` in it.
- **giong-quic**: at a server whose 1,024 places for new connections are all taken, each
  connection counts for the address it began from, no longer for the one its last packet came
  from. Someone who held all places and could forge source addresses made them look like a
  thousand clients', and everyone else was refused, or like one victim's, whose handshake then
  gave way. It took an application that lets finished connections wait, at a limit of its own
  say.
- **giong-quic**: a server whose places are all taken works out which connection makes room for a
  new client once in 10 ms, not for every client that asks. One client could have it done with
  each packet: 5 to 7 µs of CPU time for an Initial it refuses, 119 to 246 µs in 1.6.37
  ([measured](bench/results/quic/full-server-2026-12/README.md)).
- **giong-quic**, **giong-http**: a peer can no longer have the server hold more unread data than
  the connection's window (`TransportConfig::windows`, 8 MiB by default). A stream it reset, and
  that the application then dropped without reading all that had come, gave the unread bytes back
  to the window twice. With enough of them only the windows of the streams it may have open were
  left as a limit: 200 MiB on a connection with the defaults. On the default engine, since 1.3.0.
  Over HTTP/3 it was enough that a handler streams request bodies (`Handler::stream_body`) and
  answers without reading one to its end; a handler that gets the whole body is not affected.

## [1.6.37] - 2026-12-24

This release fixes three faults of `giong-quic` servers, HTTP/3 included, two of them security
holes: take it soon if you serve either. One client could hold all 1,024 places for new
connections for as long as it liked, and keep everyone else out: a handshake now has 30 seconds,
and when no place is free, whoever holds the most gives one up. Endpoints of one configuration at
several addresses no longer give away the tokens that end each other's connections. And a service
that binds its new endpoint before it drops the old one on the same worker no longer cuts about
half of the live connections. A third hole is closed in `giong-http`'s client: its error for a
URL it cannot use no longer repeats a password written in it, which then stood in logs.
`Server::write_timeout` no longer cuts off a client on Linux that reads slowly but steadily: with
the default of 30 seconds, one that read a 12 MB answer at 40 KB/s lost it after 5.5 MB. `giong
mcp` and `giong-mcp` speak MCP 2026-07-28 beside the versions before it. And the gateway's job
queue measures a first batch before it takes batches for the cheaper way, where the provider's
prompt cache could make the realtime lane cheaper.

### Added

- **giong-cli**: `giong mcp` speaks MCP 2026-07-28, the version without an `initialize`
  handshake, beside 2025-06-18 and older. An agent that speaks only the new version could not
  use it before.
- **giong-mcp**: speaks MCP 2026-07-28, the version without an `initialize` handshake, beside
  2025-11-25, 2025-06-18 and 2025-03-26 on the same address. A client that speaks only the new
  version could not connect before. `server/discover`, `tools/list` and `tools/call` answer as
  that version asks, and a request whose `Mcp-*` headers do not say what its body says is
  refused.

### Changed

- **giong-gateway**: `Jobs` no longer takes it that a batch reads nothing from the provider's
  prompt cache. Where the realtime lane with the cache would cost less than such a batch, a
  quarter of the jobs (16 to 1,000) now goes in a first batch, and the rest waits for it and
  takes the lane that cost less. Measured at Anthropic, a batch that read from the cache cost
  less than half of the realtime lane the run would have taken. Only with the feature `jobs`,
  `Backend::batch` and `Model::price`.
- **giong-mcp**: a request with more than one `MCP-Protocol-Version` header, or one that is not
  ASCII, gets `400` with `-32020`. Of several, the first one counted before.
- **giong-mcp**: a request with an `MCP-Protocol-Version` the server does not speak still gets
  `400`, now with a JSON-RPC error (`-32022`) that lists the versions it does speak, instead of
  `{"error": "unsupported MCP-Protocol-Version"}`.
- **giong-quic**: endpoints of one `ServerConfig` at several addresses have a stateless reset
  key each. `ServerConfig::stateless_reset_key` is that of the first address bound, the others
  are made from it and from how many addresses came before: bind them in the same order on
  every server that shares the key, and after a restart. See Security below.

### Fixed

- **giong-http**: `Server::write_timeout` no longer cuts off a client that reads slowly but
  steadily over TCP on Linux. The server took the socket becoming writable for the sign that
  the client had taken something, and Linux reports that only once about a third of what the
  socket holds has gone, which can be more than a megabyte. With the default of 30 seconds, a
  client that read a 12 MB answer at 40 KB/s lost it after 5.5 MB. Before a write is given up,
  the server now asks the kernel what the client has acknowledged, over HTTP/1.1 and HTTP/2,
  plain and TLS, and so does the HTTP/2 client for what it uploads. Where the system keeps no
  such count (macOS, Windows, gVisor), only the socket's own news counts, as before: there a
  client slow enough can still lose its answer. A client that takes nothing is dropped up to an
  eighth of the timeout later than before. The timeout sets no minimum rate, as documented: a
  client that takes a few bytes within each one now keeps its connection, where it could lose
  it before. `Server::max_connections_per_ip` limits how many of those one client can have
  ([#1105](https://github.com/giong-run/Giong/issues/1105)).
- **giong-quic**: a service may bind its new `Endpoint` before it drops the old one on the
  same worker. The kernel spreads the old one's clients over both sockets, and the new
  endpoint answered their packets with a stateless reset, which cut about half of the live
  connections of a server with one worker. The old endpoint also refused new clients for as
  long as its last connections went on. Connection IDs now say which of a worker's endpoints
  they belong to, each passes on what is the other's, and a closed endpoint passes new clients
  on to an open one.

### Security

- **giong-http**: the client's error for a URL it cannot use (E1101) no longer repeats a user
  name and password written in the URL: it shows `https://***@host/`. Such errors often end up
  in logs.
- **giong-quic**: one client can no longer keep all others out of a server. An endpoint holds
  1,024 connections its application has not accepted yet, handshakes included, and refused
  every client past them. Each packet of an unfinished handshake started its idle timeout
  again, so one machine could hold every place for as long as it liked. A handshake now has 30
  seconds, whatever the client sends. When no place is free, a connection that is over gives
  way first, then one of the address or network that holds the most places, then a handshake
  more than three seconds old. This is in the default engine; the native one
  (`unstable-native-quic`) does not have it yet.
- **giong-quic**: endpoints of one `ServerConfig` bound to different addresses no longer give
  away each other's stateless reset tokens. Who saw a client's packets could send one to
  another address of the server and use the answer to end the connection (RFC 9000, section
  21.11).

## [1.6.36] - 2026-12-24

A connection that waits for long on io_uring now takes 600 bytes less, whoever reads it. 1.6.34
did this for the idle connections that `giong-http` parks and for silent WebSockets; now the
driver finds the others by itself: HTTP/2 and gRPC connections, and every `TcpStream` or
`UnixStream` read with `recv`. A stream that has waited 15 to 30 seconds waits in the kernel with
a poll request instead of a receive. With 8,000 idle connections a plain TCP connection takes 904
bytes in all, process and kernel together, instead of 1,503 (epoll: 776), and an HTTP/2
connection 2,686 instead of 3,285 (epoll: 2,557). There is nothing to turn on, no timer for each
connection, and an idle worker still sleeps. The price is CPU, for connections with long pauses
only: 5 to 7 µs more for a request that ends such a pause, and 6 to 12 µs once, the first time.
When 8,000 connections went to rest together, the median request of the busy ones beside them
took about 2 µs longer, and the p99 about 30 µs, for half a second. Connections that receive
something at least every 15 seconds cost what they did. Above about 16,000 connections per worker
some keep the receive, and Linux 6.0 and 6.1.0 to 6.1.6, which can lose a poll request, wait as
before. The rest is tests: those that took a short sleep for a pause of the worker now wait for
the pause itself.

### Changed

- **giong**: on io_uring, a stream that has waited for data for 15 to 30 seconds (`recv` on a
  `TcpStream` or `UnixStream`, and so HTTP/2 and gRPC connections) waits in the kernel with a poll
  request instead of a receive, as connections parked by giong-http already did. With 8,000 idle
  connections a plain TCP connection takes 904 bytes in all, process and kernel, instead of 1,503,
  and an HTTP/2 connection 2,686 instead of 3,285. Connections that receive something at least
  every 15 seconds cost what they did; the others 5 to 7 µs more of CPU per wake-up, and 6 to 12 µs
  once, the first time. Above about 16,000 connections per worker some keep the receive. Not on
  Linux 6.0 and 6.1.0 to 6.1.6 (`bench/results/long-waits`).

## [1.6.35] - 2026-12-23

`giong-gateway` gets a queue for AI work in bulk: `Jobs`, behind the new cargo feature `jobs`,
off by default. A plain loop over a provider's API starts again after a crash, takes an unusable
answer for a good one, and knows the price of a token but not of a usable answer. `Jobs` keeps
the run in a folder. Started again, it sends only what is left; an answer your code turns down is
asked for again; and the report has the cost of each accepted answer, from the prices you set.
Work that may wait goes through Anthropic's or OpenAI's batch API, at half the list price of its
tokens, unless the prompt cache makes sending it now cheaper; what a batch has not done 30
minutes before a job is due is sent at once. In the test, 100 made-up records and a process
killed three times end with one accepted answer for each record, none asked for again once
accepted, and a report that has every token the provider charged, except for the requests a kill
cut off while they were being answered: at most one for each slot. The providers in that test are
mocks. The batch lanes have not run against the real APIs yet, so what they save in practice is
not measured. The feature needs Rust 1.89, and without it the gateway is as fast as before. The
rest is tests, CI and measured baselines: two tests that failed by chance no longer do.

### Added

- **giong-gateway**: `Jobs`, a queue for work in bulk, behind the new cargo feature `jobs`
  (off by default; it needs Rust 1.89). A run lives in a folder: started again after a crash
  it sends only what is left, an answer your closure turns down is asked for again, and the
  report gives the cost of each accepted answer from the prices you set with `Model::price`
  (`"price"` in the file). The jobs go through the gateway's own queue and slots, with rate
  limits and a share of a fair queue of their own. New codes `GIONG-E4423` (the run's folder
  cannot be used) and `GIONG-E4424` (a job ID used for other content).
- **giong-gateway**: `Jobs` can send work that may wait through Anthropic's Message Batches API
  and OpenAI's Batch API, at half the price of its tokens: `Backend::batch` (`"batch"` in the
  file, off by default) and, for each job, `Job::finish_within` and `Job::provider_may_store`.
  A run takes the realtime lane where its prompt cache makes that cheaper, cancels a batch in
  time for its jobs' deadlines, finds a batch again whose submission a crash cut off instead of
  sending it twice, and deletes it at the provider once its answers are recorded.
  `Price::batch_factor` is what a batch costs of the usual price. New code `GIONG-E4425` (the
  provider refused a whole batch).

## [1.6.34] - 2026-12-23

An idle connection on io_uring takes less than half the memory it did. A connection that
`giong-http` has parked now waits in the kernel with a poll request instead of a receive: with
10,000 idle connections each takes 444 bytes in all, process and kernel together, instead of
1,049 (epoll: 434). A WebSocket that has been silent for half its idle timeout does the same,
1,477 bytes instead of 2,080 with 8,000 of them. The price is CPU, paid once as a connection goes
quiet: 3 to 7 µs the first time an HTTP connection parks, 13 µs for a WebSocket after each time
it was busy. Above about 16,000 connections per worker some keep the receive, so that this cost
does not grow with their number and the saving gets smaller: 336 bytes of kernel memory on
average at 19,000, against 257 at 10,000 and 864 before. Linux 6.0 and 6.1.0 to 6.1.6, which can
lose a poll request, wait as before. A parked connection also keeps its client's IPv4 address, so
its next request no longer starts with a `getpeername` call. The rest is tests: two that failed
when the machine stood still or by chance no longer do, and a third now says which side was late.

### Changed

- **giong**, **giong-http**: on io_uring, a connection that giong-http has parked
  (`Server::park_idle_after`) waits in the kernel with a poll request instead of a receive.
  With 10,000 idle connections each takes 257 bytes of kernel memory instead of 863, and with
  the process's share about 444 bytes in all instead of 1,049; epoll takes about 434. The first
  time a connection parks costs 3 to 7 µs more of CPU, once. Above about 16,000 connections per
  worker (with a ring of the default size) that would grow with their number, so some keep the
  receive then: with 19,000 the kernel part is 336 bytes on average. Not on Linux 6.0 and 6.1.0
  to 6.1.6 (`bench/results/idle-rest`).
- **giong-http**: on io_uring, a WebSocket that has been silent for half its idle timeout waits in
  the kernel with a poll request instead of a receive, on the server and in the client. With 8,000
  silent connections each takes about 1,477 bytes in all, process and kernel, instead of 2,080.
  Going silent costs 13 µs more of CPU, once after each time it was busy
  (`bench/results/idle-rest`).
- **giong-http**: a parked connection (`Server::park_idle_after`) keeps its client's IPv4 address
  and port, in space its entry had free, so its next request no longer starts with a
  `getpeername` call. An IPv6 client's address is still asked for.

## [1.6.33] - 2026-12-22

With io_uring on Linux 6.12 and newer, receives no longer wait forever while a worker's receive
pool is free. The pool lends its buffers to the kernel through two rings, one for each kind of
receive, and a burst through the first ring to be used could lend it every buffer: the first
receive of the other kind then waited until the first kind received again, forever on a quiet
worker. A client could bring a `giong-http` server there from outside, in earlier releases and
with the default configuration: after 64 chunked uploads of 1 MB to one worker, a later `POST`
with a `content-length` got no answer in 10 of 10 rounds, and in none of 10 now. epoll never had
the fault. Each ring now leaves the other the buffers it starts with; upload speed is unchanged
(72,934 requests a second against 72,054 and 72,070). With 64 MB of uploads in flight, right at
the server's memory budget for requests, 16 of 480 uploads were refused with `503` where none
was before; in the same test later clients went without an answer in 18 of 30 rounds before, and
in none now. In `giong-mcp`, `overview` no longer reports a worker that slept between two
samples as blocked. The rest is tests and CI: the merge queue builds and tests in parallel,
stops runs that cannot pass any more, and runs new tests many times before they merge.

### Fixed

- **giong-mcp**: `overview` no longer reports a worker as blocked inside one poll when it went
  to sleep between two of the watch's samples and looks awake only because a waker has
  cleared its sleeping flag before its thread ran again: time asleep since the last sample
  now counts as the worker moving on, as its ticks and polls do
  ([#1089](https://github.com/giong-run/Giong/issues/1089)).
- **giong**: with io_uring on Linux 6.12 and newer, one kind of receive can no longer take every
  buffer of a worker's receive pool from the other. Stream receives take buffers from one ring;
  datagrams, and streams read one buffer at a time (after `recv_into`, or on a saturated worker),
  take them from another. A burst through the first ring to be used could lend it the whole pool,
  and the first receive through the other then waited with every buffer free, until the first
  kind received again: forever on a quiet worker. A **giong-http** server with its default
  configuration got there when 64 clients sent chunked 1 MB bodies to one worker at once: a
  later upload to that worker got no answer. Each ring now leaves the other the buffers it
  starts with.

## [1.6.32] - 2026-12-22

With io_uring on Linux 6.13 and newer, a busy worker no longer leaves some connections unserved
for many turns when their operations run inside a `task::Scope` with a deadline: the driver
stopped collecting completions at the first pass of the kernel's deferred work that reported
nothing, and the ends of linked timeouts are such items. One worker reading and answering under a
deadline with 256 connections, where a connection could wait over a second: p99.9 207,618 µs
before, 8,675 µs after, 7,766 µs on epoll, with the same requests a second; the median rises from
3,269 to 3,973 µs (3,752 on epoll), since no connection is passed over any more. With 64
connections the p99.9 goes from 7,586 to 3,219 µs and, with the order of service of 1.6.31 now
also kept for operations with a deadline, the p99 from 2,130 to 1,454 µs (1,520 on epoll). In
`giong-tls`, `TlsStream::shutdown` returns `Ok` instead of `ENOTCONN` when the peer resets the
connection after the `close_notify` alert went out, a rare race seen only with kernel TLS. The
`/v1/responses` route of `giong-gateway` has now been tried against OpenAI's own API, with the
raw exchanges in the repository, and an order test of the io_uring driver no longer assumes that
a loopback write reaches its socket within one turn.

### Changed

- **giong**: with io_uring, the order of service for a batch of completions (a task
  whose operation was waiting in the kernel runs before the tasks whose operation was
  submitted and done in that same visit) now also holds for operations inside a
  `task::Scope` that has a deadline: the p99 of the 64 connections above goes from
  2,130 to 1,454 µs (1,520 on epoll).

### Fixed

- **giong-tls**: `TlsStream::shutdown` returns `Ok` instead of `ENOTCONN` ("Transport endpoint
  is not connected") when the peer resets the connection after the `close_notify` alert went
  out, just before the TCP sending direction is closed. It already returned `Ok` when the alert
  itself met `EPIPE` or `ECONNRESET`; the sending direction is closed either way and nobody is
  left to tell. Seen only with kernel TLS: three times in twelve two-hour soak runs (about 66 million
  connections), on either side of a clean close
  ([#1080](https://github.com/giong-run/Giong/issues/1080)).
- **giong**: with io_uring on Linux 6.13 and newer, a busy worker no longer leaves some
  connections unserved for many turns of its event loop when their operations run inside
  a `task::Scope` that has a deadline. Each such operation that completes leaves the end
  of its linked timeout as an item of the kernel's deferred work that reports nothing,
  the kernel runs 20 items in a pass, and the driver stopped collecting at the first
  pass that reported nothing, so the completions queued behind those items waited
  longer with every turn. One worker reading and answering under a deadline: with 64
  connections the p99.9 goes from 7,586 to 3,219 µs (3,080 on epoll); with 256, where a
  connection could wait over a second, from 207,618 to 8,675 µs (7,766 on epoll), and
  the median rises from 3,269 to 3,973 µs (3,752 on epoll) with the same requests a
  second, since no connection is passed over any more
  (`bench/results/waited-first`). Operations without a deadline were not affected.

## [1.6.31] - 2026-12-21

With io_uring, a connection that was not served in one turn of a busy worker is now served first
in the next. The kernel posts the completions of what a visit has just submitted before those of
operations that were waiting in it, so a connection that missed a turn came out behind every
connection that had just been served; the tasks whose operation was waiting now run first, for a
`recv` from the pool, a `read` into the caller's own buffer and every other single operation.
giong-http with 64 connections and 65,536-byte answers on one core: p99 1,495 and 1,696 µs before
(two runs of one build), 1,311 µs after, 1,188 µs on epoll; a server that reads each request into
its own buffer: 1,561 and 1,479 µs before, 1,188 µs after, 1,151 µs on epoll, and with 16
connections 410 and 421 µs before, 286 µs after, 292 µs on epoll. Requests a second did not move
by an amount the runs can show; with 256 connections, or 1,024-byte answers, the runs show no
difference; a single operation pays four instructions for it when it completes. This changes the
order in which tasks run after a visit of the kernel, which was never promised and is not now; an
operation with a `Scope` deadline keeps the kernel's order. Fixed in `giong-gateway`, a fault
1.6.30 brought: with `cache_hints` on, a Messages request for an `Engine::Anthropic` backend that
carried an `instructions` field and no `system` had that field rewritten into a marked text
block; it now goes on as the client sent it.

### Changed

- **giong**: with io_uring, when the kernel hands over a batch of completions, the tasks
  whose operation was waiting in the kernel now run before the tasks whose operation
  (a stream receive, a `read` into the caller's own buffer, any single operation) was
  submitted and done in that same visit. The kernel posts them the other way
  round, so on a busy worker a connection that was not served in one turn was served
  last in the next, behind every connection that had just been served. giong-http with
  64 connections and 65,536-byte answers on one core: p99 1,495 and 1,696 µs before (two
  runs of one build), 1,311 µs after, 1,188 µs on epoll, at the same requests a second;
  with 16 or 256 connections, or 1,024-byte answers, the runs show no difference in
  either direction (`bench/results/waited-first`). A server that reads each request
  into its own buffer: with 64 connections p99 1,561 and 1,479 µs before, 1,188 µs after,
  1,151 µs on epoll; with 16 connections 410 and 421 µs before, 286 µs after, 292 µs on
  epoll; requests a second are not told apart. A single operation pays four instructions
  for it when it completes (`tcp-echo` on io_uring +0.13%). The order in which tasks run
  after a visit of the kernel was never promised and is not now. An operation with a
  `Scope` deadline keeps the kernel's order.

### Fixed

- **giong-gateway**: with `cache_hints`, a Messages request for an `Engine::Anthropic`
  backend that has an `instructions` field and no `system` goes on with that field as
  sent. Since 1.6.30, which made `instructions` the start of the prompt for routing
  (the Responses API's name for it), the gateway took it for the system prompt and from
  the second such request turned it into a text block with a `cache_control`. Found by
  the `cache_hints` fuzz target.

## [1.6.30] - 2026-12-21

On the epoll driver the runtime no longer asks the kernel what it already knows: an `accept` on a
listener that had no connection, and a `read` or `recv_into` on a stream that had no more bytes,
wait for epoll's word instead of trying again, so giong-postgres makes three system calls a
statement where it made four (its throughput did not move by an amount the runs can show), and
ten waves of 20,000 tasks that give up an `accept` on a silent listener take 0.14 s instead of
0.79 s (Tokio 1.54: 0.25 s). On epoll and kqueue a waiting `read_from` or send no longer looks
for itself among the others on its socket: 200,000 `read_from` given up on one socket take 0.37 s
instead of 12.3 s. Fixed with io_uring: a `read` or `read_from` that was given up, under a
timeout or in a `select`, could still take the bytes or the datagram that arrived right after it,
into a buffer nobody read. A change that comes with the fix: with io_uring an operation whose
future is dropped in the turn it was first polled in is no longer handed to the kernel, so such a
`write` is not sent, where it usually went out before; and on a kernel without deferred task work
(Linux 6.0) each read given up costs one system call more. `giong-gateway` serves OpenAI's
Responses API, `POST /v1/responses`, passed to the model's engine as it is with the queue,
limits, receipts and failover of the other routes, so OpenAI's models that take function tools on
that API alone can be given tools through the gateway; no request went to OpenAI's own API
through the route before this release, the tests run against a mock in the form of OpenAI's
reference.

### Added

- **giong-gateway**: `POST /v1/responses` (also `/responses`), OpenAI's Responses API,
  passed to the model's engine as it is, with the queue, limits, receipts and failover
  of the other routes. Its usage is read for the token limits and metrics, also from a
  stream's last event when that is longer than 64 KiB. Not translated: an
  `Engine::Anthropic` backend answers `GIONG-E4409`; the stored-response routes
  (`/v1/responses/{id}`) are not served. OpenAI's models that take function tools on
  this API alone (`gpt-6.2-sol`, `gpt-6.2-astra`, `gpt-6.3-astra` in December 2026) can
  now be used with tools through the gateway.

### Changed

- **giong**: on the epoll driver, an `accept` on a listener that had no connection, and a
  `read` or `recv_into` on a stream that had no more bytes, wait without asking the
  kernel again until epoll reports the socket readable (a `recv` has done so since
  1.6.19). A client that sends a request and reads the answer into its own buffer made
  two `recv` calls for it, the first of which found nothing: giong-postgres now makes
  three system calls a statement where it made four. Tasks that give up an `accept` under
  a timeout on a silent listener, ten waves of 20,000: 0.79 s → 0.14 s (Tokio 1.54:
  0.25 s). Throughput of the PostgreSQL client did not move by an amount the runs can
  show (`bench/results/epoll-asks-once`).
- **giong**: on the epoll and kqueue drivers, a `read_from` or a send that waits no longer
  looks for itself among the other operations waiting on its socket when it is dropped or
  polled again. 200,000 `read_from` given up on one socket: 12.3 s → 0.37 s.

### Fixed

- **giong**: with io_uring, a `read` or `read_from` that was given up, under a timeout or
  in a `select` for instance, no longer takes the bytes or the datagram that arrive right
  after it. Two cases lost them into a buffer nobody read. On every kernel: a read
  dropped in the turn it was first polled in was still handed to the kernel at the end
  of that turn, with its cancellation behind it, and took what was in the socket by
  then; it is now withdrawn before the kernel sees it. On a kernel without deferred task
  work (Linux 6.0): the cancellation of a read the kernel already had waited for the
  worker's next visit to the kernel, and the kernel completed the read as soon as data
  came; the cancellation now goes to the kernel when the future is dropped, at one
  system call for each read given up on those kernels. epoll and kqueue were not
  affected. What `read`'s documentation says is unchanged: bytes a read had already
  taken when it was dropped are lost. The withdrawal holds for every operation, not for
  reads alone: with io_uring a `write`, a `send_to`, a `connect` or a file operation
  whose future is dropped in the turn it was first polled in is not handed to the
  kernel any more, so such a write is not sent, where it usually went out before. A
  close still runs to its end. epoll and kqueue make the attempt at the first poll, as
  before.

## [1.6.29] - 2026-12-20

`giong-gateway` takes OpenAI's and Anthropic's own APIs as engines (`Engine::OpenAi`,
`Engine::Anthropic`), beside local engines or alone: each gets the backend's key in the header it
reads, and a key the provider refuses is the new `GIONG-E4419`, not the provider's answer.
`Backend::cache_hints`, off by default, marks requests for the provider's prompt cache when the
client did not: measured at Anthropic with `claude-opus-5-5`, requests that share a system prompt
cost 0.21 times and conversations 0.31 times what they cost without it, in tokens at the input
price, and a prompt sent once costs the same; at OpenAI (`gpt-5.5`, `gpt-6.1-terra`) it changed
nothing, since OpenAI caches by itself. A `401` from any engine now makes the gateway read the
backend's key file again. In the runtime, a wait on a socket that is given up (a `recv_from`,
`read_from` or `accept` under a `timeout` or in a `select`) no longer stays with the socket on
epoll and kqueue: 200,000 receives given up on a silent socket hold 22 MB instead of 177 MB and
take 0.17 s instead of 21.7 s. A change for programs with several tasks in `accept` on one
listener or in `recv_from` on one datagram socket: they are now woken one at a time, the one that
has waited longest first, on every driver (epoll and kqueue woke all of them), and a task that
keeps its wait without polling it holds up nobody behind it; one wave of 200,000 `recv_from`
under a timeout on one socket takes 0.23 s with io_uring and 0.28 s with epoll instead of 11.4 s
and 22.9 s (Tokio 1.54: 0.31 s). Fixed with io_uring: of two tasks accepting on one listener the
first never got a connection, a task waiting in two `recv_from` on one socket lost its place when
it dropped one, and a worker with 8,000 receives given up took 17 s to shut down (now 4 ms).

### Added

- **giong-gateway**: `Engine::OpenAi` and `Engine::Anthropic` (`"engine": "openai"`,
  `"anthropic"`): the providers' own APIs as backends of a model, beside local engines
  or alone. Each gets the backend's key in the header it reads (`Authorization: Bearer`
  for OpenAI; `x-api-key` for Anthropic's Messages API, with `anthropic-version:
  2023-06-01` when the client sent none). A provider that refuses the key is the new
  `GIONG-E4419` (`502`), not the provider's own answer; the backend is set aside, another
  backend of the model answers, and a key file written anew in place is read again.
- **giong-gateway**: `Backend::cache_hints` (`"cache_hints": true`), off by default, for
  those two engines: a request the client did not mark for the provider's prompt cache
  gets Anthropic's `cache_control` where the gateway has seen the prompt repeat (on the
  system prompt or the last tool from the second request that has them, and at the top
  level when a request goes on from one sent before) or OpenAI's `prompt_cache_key` (from
  the tools and the leading system messages). It is the one case where the gateway
  changes a request's body beyond its `model`. At Anthropic a prompt sent only once
  costs the same with it, one sent exactly twice costs more. Measured at the providers
  on 2026-12-20: with `claude-opus-5-5`, requests sharing a system prompt cost 0.21
  times and conversations 0.31 times what they cost without it, in tokens at the input
  price; with `gpt-5.5` and `gpt-6.1-terra` it changed nothing, since OpenAI caches by
  itself (`bench/results/gateway/2026-12-20-cloud-cache*`).

### Changed

- **giong**: tasks that wait in `accept` on one listener, or in `recv_from` on one datagram
  socket, no longer cost each other anything, and are woken one at a time, the one that
  has waited longest first, on every driver (epoll and kqueue woke all of them for each
  connection or datagram). Every driver looked through the tasks already waiting when one
  more came; now each waiting future has a seat in a list it joins and leaves without a
  search. One wave of 200,000 `recv_from` under a timeout on one socket: 11.4 s with
  io_uring and 22.9 s with epoll → 0.23 s and 0.28 s (Tokio 1.54: 0.31 s). One task
  waiting, the usual case, uses no list at all. A task that keeps its `accept` or
  `recv_from` without polling it (the other arm of a `select` is busy) holds up nobody
  behind it: when it was woken and has not looked by the end of its turn, the next one is
  woken instead, and its wait goes to the back of the line until it polls again.
- **giong**: with io_uring, a closed connection no longer costs a lookup in a hash table
  that was nearly always empty. Instructions per operation (`bench/instr`): a TCP
  connection opened, used once and closed −4.2%, a UDP echo −7.8%, a TCP echo −1.2%.
- **giong-gateway**: a `401` from an engine makes the gateway read the backend's key
  file again for the next request (`Backend::api_key_file`); the `401` of a local engine
  still goes to the client as it is.

### Fixed

- **giong**: a wait on a socket that is given up no longer stays with the socket. On the
  epoll and kqueue drivers a `recv_from`, `read_from` or `accept` dropped before it was
  served (under a `timeout`, in a `select`) left its task's waker in the socket's list
  until the socket next became readable: on a UDP socket or a listener that stays silent,
  one for every task that ever waited there, each keeping its task's memory, and each
  compared with every task that came to wait. 200,000 receives given up on a silent
  socket, 20,000 at a time: 177 MB resident → 22 MB, 21.7 s → 0.17 s
  (`bench/results/waits-given-up`). On Windows the same wakers stayed in the driver's
  lists; they no longer do.
- **giong**: with io_uring, a connection goes to the task that has waited longest in
  `accept`, and every task that waits there gets one. The listener kept only the task that
  asked last: of two tasks accepting on the same listener the first never got a
  connection, and when the task that was woken for one had dropped its `accept`, nobody
  else was woken for it.
- **giong**: with io_uring, a task that waits in two `recv_from` on one socket and drops one
  of them keeps the other. The task's place among those waiting went with the one dropped,
  and the next datagram did not wake it.
- **giong**: with io_uring, a worker ends at once when thousands of operations were given up
  just before, or are still waiting. Shutting down took the square of their number, in the
  kernel, where no signal ends the process (8,000 receives: 17 s, now 4 ms), and the
  driver and its buffers were leaked at the end of it.

## [1.6.28] - 2026-12-20

With io_uring, a stream write of 64 KiB or more from a buffer of the task's own (a `Vec`, a
`String`, an owned `Cow`) goes to the kernel at once instead of waiting for the end of the
worker's turn, by when the bytes had left the cache and the answer had waited for the others to
be built. On one core, `giong-http` answers of 64 KiB built for each request over 64 connections
go from 54,500 to 67,300 requests a second (epoll 64,600) and answers of 256 KiB over 16
connections from 19,600 to 23,800, where epoll is still ahead with 27,000; smaller writes and
shared bytes are sent as before. Also with io_uring, a receive that finds no buffer now waits in
the driver, the one that has waited longest first, instead of being submitted again in every
turn: 64 KiB uploads over 8,000 connections on one core go from 30,100 to 44,500 requests a
second, with epoll still ahead on this row at 49,400. Fixed: on Windows, a `UdpSocket::read_from`
on the socket that bound an address no longer misses a datagram handed to it while a second
socket of the process joins the address; and `giong-gateway` no longer refuses an engine's start
with `GIONG-E4412` for a port that nothing holds, which happened when another thread of the
process started a process in the moment the gateway looked at the port.

### Changed

- **giong**: with io_uring, a stream write of 64 KiB or more from a buffer of the task's
  own (a `Vec`, a `String`, an owned `Cow`) goes to the kernel at once, also while other
  tasks of the worker are runnable, instead of waiting in the submission queue for the end
  of the worker's turn: by then the bytes the task had just written had left the cache and
  the answer had waited for the others to be built. Smaller writes and shared bytes
  (`'static`, `Rc<[u8]>`, `Arc<[u8]>`) are sent as before. On one core, with a load
  generator that never sleeps: `giong-http` answers of 64 KiB built for each request over
  64 connections, 54,500 → 67,300 requests per second (epoll 64,600); of 256 KiB over 16
  connections, 19,600 → 23,800, the 99th percentile of the latency 1,421 → 936 µs; a raw
  server's 64 KiB answers over 16 connections, 58,900 → 63,100, 532 → 378 µs
  (`bench/results/large-sends`).

### Fixed

- **giong** (Windows): a `UdpSocket::read_from` on the socket that bound an address did
  not see a datagram handed to it while a second socket of the process joined the address:
  if the join came between the read's look at the socket and the start of its receive, a
  datagram that had arrived by then waited until the next datagram reached the socket,
  which a peer waiting for its answer never sent. The receive now ends when the address
  becomes shared, and the read goes on with the datagrams handed to its socket. `recv_from`
  was not affected ([#1047](https://github.com/giong-run/Giong/issues/1047)).
- **giong-gateway**: an engine's start is no longer refused with `GIONG-E4412` ("another
  program listens on its port") for a port that nothing holds. The gateway learns whether
  an engine's `{port}` is free by listening on it for a moment, when it is built and before
  each start. A process that another thread started in that moment (an engine of a second
  `Gateway` in the same process) kept a copy of that listener from its fork to its exec,
  and a start that looked at the port before that exec found it taken. The gateway now
  starts no process while it probes a port, and probes none while it starts one. Seen in
  the gateway's own tests, where nine gateways start engines side by side
  ([#1002](https://github.com/giong-run/Giong/issues/1002)); one gateway alone picks its
  ports before it starts anything. A process that your own code starts in that moment
  still keeps the copy until its exec.
- **giong**: with io_uring, a worker with more connections that read bodies with
  `recv_into` (uploads; request bodies in giong-http) and have their next request waiting
  than it has receive buffers no longer submits a receive for every one of them in every
  turn of the event loop, to have all but as many as there were buffers come back with
  `ENOBUFS`. A receive that has no buffer to take now waits in the driver, and the driver
  submits as many as there are buffers, the one that has waited longest first. No more
  memory is held and no setting is added; a worker whose receives all find a buffer does
  what it did. 64 KiB uploads over 8,000 connections on one core, with a load generator
  that never sleeps: 30,100 → 44,500 requests per second, 31.2 → 21.1 µs of CPU per
  request, the 99th percentile of the latency 362 → 250 ms, 34 → 3 submissions per
  request. The epoll driver is still ahead on this row (49,400 requests per second,
  19.4 µs, 174 ms; `bench/results/starved-receives`).

## [1.6.27] - 2026-12-19

`giong-gateway epp` makes the gateway an endpoint picker for Kubernetes: a gateway built on Envoy
(Envoy Gateway, Istio, kgateway, GKE) asks it which pod of an `InferencePool` serves a request,
and it answers with the gateway's own routing, the pod that holds the conversation's prompt cache
first. It was checked behind Envoy 1.36.2 and against the API server of Kubernetes 1.38, not yet
in a cluster behind one of those gateways. With it comes `giong_http::Server::max_stream_resets`,
for a listener whose clients are proxies that end streams by cancelling them, as Envoy does to an
external processor; the default is unchanged. Security: over HTTP/2 and HTTP/3 a request's
decoded head now counts against `Server::max_buffered_request_bytes` past its first 4 KiB, as
that limit's documentation said it did. It did not, and 13 KB sent on a connection made the
server keep 6.5 MB, 16 connections 104 MB (the "HTTP/2 Bomb" of June 2026, cut to stay under
`max_head_size`). Streams whose head does not fit the worker's budget are now refused with
`REFUSED_STREAM` (`H3_REQUEST_REJECTED` over HTTP/3) and `GIONG-E1120`: a change only for a
server whose budget is full; requests with heads of 4 KiB or less are not affected. Two more
holes are closed in the native QUIC engine (`unstable-native-quic`), which the default engine did
not have. Faster: a worker's run queue holds the addresses of its tasks' blocks, so a yield
between tasks takes 12.7 ns instead of 16.8 and a wake-up and poll among 16,000 tasks 43.4 ns
instead of 50.0 (Tokio 66.8) on a 4-vCPU cloud VM, and each task takes 8 bytes less. With
io_uring, 64 KiB uploads over 4,000 connections on one core go from 12,700 to 37,000 requests a
second, level with epoll; at 8,000 such connections io_uring is still 17% behind epoll. Fixed: a
`Gateway` with an exclusive group is freed when it is dropped.

### Added

- **giong-gateway**: `giong-gateway epp --pool-name <name>`, an endpoint picker of the
  Gateway API Inference Extension for Kubernetes (Endpoint Picker Protocol 1.0.0,
  `InferencePool` of `inference.networking.k8s.io/v1`). A gateway built on Envoy (Envoy
  Gateway, Istio, kgateway, GKE) asks it over Envoy's external processing protocol which
  pod of the pool serves a request; it answers with the gateway's own routing over the
  pool's ready pods: the pod that holds the conversation's prompt cache, else the pod the
  prompt's start hashes to, never one with more than 1.25 times its share, and up to
  three endpoints for the proxy's retries. It follows the pool and its pods through the
  Kubernetes API (`get` and `watch` on `inferencepools`, `list` and `watch` on `pods`),
  keeps the pods it read last while the API cannot be used, serves the proxies over TLS
  with a certificate it signs itself (or `--cert-path`), answers gRPC health checks
  (`liveness`, `readiness`), and takes the flags of the extension's own picker. Several
  pickers of one pool put a prompt on the same pod. New codes: `GIONG-E4420` (the pool
  cannot be read), `GIONG-E4421` (the Kubernetes API cannot be used), `GIONG-E4422` (the
  proxy sent what the protocol does not allow). Checked behind Envoy 1.36.2
  (`scripts/epp-envoy.sh`) and against the API server of Kubernetes 1.38
  (`scripts/epp-kube.sh`); not yet in a cluster behind one of those gateways.
- **giong-http**: `Server::max_stream_resets(per_second)` sets how many streams a second
  one HTTP/2 connection may cancel before their answer is complete (and twice that at
  once) before the connection is closed as a rapid reset attack (`GIONG-E1116`). The
  default is unchanged: `max_concurrent_streams` a second, at least 50. It is for a
  listener whose clients are proxies of your own that end streams by cancelling them:
  Envoy ends every stream to an external processor (`ext_proc`) with `RST_STREAM`,
  however the request went, so at the default a gRPC service called that way lost its
  connection every 200 requests, and the requests in flight on it. `giong-gateway epp`
  sets it for its own port.

### Changed

- **giong**: a worker's run queue holds the addresses of its tasks' blocks instead of slot
  numbers of its task table, and the head of a task's block has what a poll reads: waking
  a task and polling it touch the task's block and nothing else. Before, every poll took
  the task out of its table slot and put it back, and with thousands of tasks the slot was
  a cache miss of its own. Against main on a 4-vCPU cloud VM, alternating runs: a yield
  between tasks 16.8 -> 12.7 ns (171 instructions instead of 199); 1,000 tasks woken in
  random order 28.8 -> 25.8 ns per wake-up and poll, 16,000 tasks 50.0 -> 43.4 (Tokio
  45.6 and 66.8), with no measurable difference at 128,000 and 1,000,000 tasks on that
  machine; callgrind's cache simulation counts 68 fewer instructions (338 -> 270) and 1.5
  fewer first-level cache misses per wake-up and poll of a cold task. A spawn takes 36
  instructions fewer (563 -> 527) and each task 8 bytes less (184 -> 176 heap bytes per
  idle task). Every `bench/instr` row is at main's count or below (channel -2.0% and
  -2.3%, redis-get -1.1%, tcp-echo -0.8% and -0.7%). No API change. Raw data in
  `bench/results/run-queue`.

### Fixed

- **giong-gateway**: a `Gateway` with an exclusive group (`Launch::exclusive_group`) is
  freed when it is dropped. The launchers of a group held each other, so the gateway's
  launchers, with their commands and logs, stayed allocated for the life of the process:
  a few kilobytes for each gateway built, which a process that builds one and serves
  until it exits never noticed, and which kept the nightly AddressSanitizer run red
  ([#1038](https://github.com/giong-run/Giong/issues/1038)).
- **giong**: with io_uring, a worker with more connections that read with `recv_into`
  (uploads; request bodies in giong-http) than it has receive buffers no longer spends most
  of its time looking for unread data to move out of the buffer pool. Each receive that
  found no free buffer scanned every operation of the worker; now one scan is made in a
  turn of the event loop, which moves the same data. 64 KiB uploads over 4,000 connections
  on one core: 12,700 → 37,000 requests per second (the epoll driver: 37,000), 73 → 26 µs
  of CPU per request (`bench/results/conns-8k`).

### Security

- **giong-http**: over HTTP/2 and HTTP/3, a request's decoded head now counts against
  `Server::max_buffered_request_bytes` past its first 4 KiB, until the request is dropped, as
  the documentation of that limit said it did. It did not: only bodies counted. HPACK and
  QPACK let a client name a field of 4 KiB with one byte, so a client could send 16 bytes on
  each of the 100 streams of a connection and make the server keep 64 KiB for each, 6.5 MB
  per connection for 13 KB sent, for as long as `request_timeout` (a body that never comes) or
  `write_timeout` (a flow-control window of 0) allows, again and again, on every connection
  it could open: 16 connections held 104 MB (the "HTTP/2 Bomb" of June 2026, cut to stay
  under `max_head_size` on every stream). Streams whose head does not fit the worker's budget
  are now refused with `REFUSED_STREAM` (`H3_REQUEST_REJECTED` over HTTP/3), `GIONG-E1120`
  on stderr; the same 16 connections hold 73 MB with the default budget of 64 MiB, and no
  more with more connections than 4 KiB for each stream. Requests with heads of 4 KiB or
  less are not affected. A connection may still hold `max_concurrent_streams` heads of
  `max_head_size` (6.4 MiB by default) while the worker's budget has room.
- **giong-quic** (native engine, `unstable-native-quic`): a peer that acknowledges nothing can
  no longer make a connection remember packets without end. The answer to a PATH_CHALLENGE
  frame now waits for room in the congestion window, or for the next probe, like every other
  packet that asks for an ACK (RFC 9002, section 7), and an answer sent to another address is
  no longer tracked. Before, each challenge got a datagram of 1,200 bytes at once, remembered
  until acknowledged: 200,000 challenges left 200,000 packets tracked, 10.5 MB held and
  244 MB sent. The default engine (quinn-proto) did not have this.
- **giong-quic** (native engine): an ACK frame that acknowledges nothing still tracked now
  costs its ranges and a search, not a pass over every packet in flight. A packet holds 280
  of the smallest ACK frames; with 5,967 packets in flight, 2,000 such packets took 3.5 s of
  CPU, and now take under 0.2 s.

## [1.6.26] - 2026-12-19

Each release now carries the `giong-gateway` command built for Linux (static musl, x86_64 and
aarch64), macOS (aarch64 and x86_64) and Windows (x86_64), with a checksum, a CycloneDX bill of
materials and signed GitHub artifact attestations, as the `giong` command has. Its build can be
repeated: the release job builds it twice, from two directories, and ships it only if both
binaries are the same bytes, and `scripts/build-gateway.sh` on the tag gives anyone with the same
compilers the binary in the archive. For `x86_64-unknown-linux-musl` a build on another machine
under other paths gave the bytes CI built; the other four targets are checked from two
directories on one runner, not yet across machines, and the archive around the binary is not
byte-for-byte repeatable. `giong-gateway/third-party.txt` names the eleven crates from outside
this repository that are compiled in (the TLS stack), and CI fails a pull request that adds one
without naming it. The bill of materials attached to a release now lists only the crates a
command is built from, for `giong` too. Fixed in a sealed gateway (`Builder::seal`, new in
1.6.25): a start of an engine right behind one that was given up was told the engine "is already
running" (`GIONG-E4412`), and the exit of an engine that ended while another start for it was on
its way was dropped, leaving whoever waited for that exit waiting.

### Added

- **giong-gateway**: a release carries the `giong-gateway` command built for Linux (static
  musl, x86_64 and aarch64), macOS (aarch64 and x86_64) and Windows (x86_64), each with a
  checksum, a CycloneDX bill of materials and GitHub artifact attestations (build
  provenance and the bill of materials), as the `giong` command has. Its build is
  repeatable: the release job builds it twice, from two directories, and ships it only if
  both binaries are the same bytes, and `scripts/build-gateway.sh` on the tag gives anyone
  with the same compilers the binary in the archive. `giong-gateway/third-party.txt` names
  the eleven crates from outside this repository that are compiled in (the TLS stack); CI
  fails a pull request that adds one without naming it.

### Fixed

- **giong-gateway**: a sealed gateway (`Builder::seal`, new in 1.6.25) that gave up a
  start of an engine and started it again at once was told the engine "is already
  running" while the one it had just had killed was still exiting, and reported that the
  engine could not be started (`GIONG-E4412`). The launch helper now waits for an engine it was told to kill.
  It also keeps the exit of an engine that ends while another start for it is on its way,
  which it dropped, leaving whoever waited for that exit waiting.
- **giong-cli**: the bill of materials attached to a release (`.cdx.json`) lists only the
  crates the command is built from. It also listed crates that another crate of the
  workspace turns on and the command is built without.

## [1.6.25] - 2026-12-19

giong-gateway gains three things, all off by default. A queue that is fair between API keys
(`Model::queue_order`, `"queue_order": "fair_by_key"`): a free slot goes to the waiting request
whose key has been served the fewest tokens, and a full queue refuses the newest waiting request
of the key with the most waiting first. With one key sending 10,000 requests at once beside five
ordinary keys on the default queue, the five lost 14 of their 147 requests and waited 27.2 s
(p99) for a first token in arrival order; fair by key they lost none and waited 1.5 s (0.26 s at
the median), against 42 ms with no burst beside them. A sealed process (`Builder::seal`,
`"seal": true`): once it serves, the gateway seals itself with `giong::sandbox::seal()`, so it
can no longer run a program or open a file by its path, and it starts its engines through a
launch helper made before the seal; a sealed gateway can still open connections anywhere. And an
engine's key read from a file into the key vault (`Backend::api_key_file`), so it is neither in
the configuration nor on the heap; a request to the engine still carries it. Sealed with the key
in a file, one worker at full load passes 0.97x the smallest requests; the other rows are within
noise. In an hour of 400 streamed answers a second, every prompt its own, the gateway's memory
went from 9.57 MiB after the first minute to 10.21 MiB, with no error in 1.44 million answers
(raw data in `bench/results/gateway/`). Security: a program that gets rights from its file (a
set-user-ID or set-group-ID bit, file capabilities) and links giong-tls could be started by a
local user as a key process and made to sign with a key file that only the program's added
rights can read; it now exits instead. Programs without such rights were not affected. This
changes one thing: a server that got its rights by `setcap` and uses
`Certificates::from_pem_isolated` now fails with `GIONG-E2030`, and works again with its rights
from the service manager (systemd's `AmbientCapabilities=`, a socket passed in).

### Added

- **giong-gateway**: `Model::queue_order` (`"queue_order"` in the configuration file) with
  `QueueOrder::FairByKey`, off by default: a free slot goes to the waiting request whose
  API key has been served the fewest tokens, answer tokens counting twice (virtual token
  counter), so a quiet key is not stuck behind a busy key's backlog; and a full queue
  refuses the newest waiting request of the key with the most waiting rather than a
  request of a key with fewer, so that backlog cannot keep the others out. Needs API keys.
  `QueueOrder::Fifo` stays the default.
- **giong-gateway**: `Builder::seal` (`"seal": true`), off by default: once it serves, the
  gateway seals its process with `giong::sandbox::seal()` (seccomp on every thread, Landlock
  where the kernel has ABI 8, checked by the self-proof), so it can no longer run a
  program or open a file by its path. It keeps reaching its engines, its key files and
  its receipts' log, and it can still open connections. Engines it starts go through a launch helper made before the seal,
  which starts and stops only the configured engines. Linux only; new code
  `GIONG-E4418`. The `giong-gateway` command builds its runtime with a sandbox when
  the file seals.
- **giong-gateway**: `Backend::api_key_file` (`"api_key_file"`): an engine's key read
  from a file the gateway keeps open into each worker's key vault (giong-tls), so it is
  neither in the configuration nor on the heap. A request to the engine still carries it,
  and its buffers are not wiped when they are freed.

### Security

- **giong-tls**: a program that gets rights from its file (a set-user-ID or set-group-ID
  bit, file capabilities) and links giong-tls no longer serves as a key process for
  whoever starts it. The function that makes a program a key process
  (`Certificates::from_pem_isolated`) runs before `main` in every such program; a local
  user could start one with `GIONG_TLS_KEY_PROCESS` set and a socket as its standard
  input, and have it read, and sign with, a key file that only the program's added
  rights can read. It now exits when the kernel says the program was started with
  rights of its own (`AT_SECURE`), and when the socket was made by a process of another
  user or group. Programs without such a bit or capabilities were not affected. A server
  that got its rights by `setcap` and used a key process now fails with `GIONG-E2030`:
  give it its rights from the service manager instead (systemd's
  `AmbientCapabilities=`, a socket passed in). Found in review.

## [1.6.24] - 2026-12-18

giong-gateway can sign a receipt for every answer, off by default (`Builder::receipts`,
`"receipts"` in the configuration file): each answer carries a `giong-receipt` number, once a
second the gateway signs the Merkle root of that second's answers with ML-DSA-65, Gióng's own
post-quantum signature, and `giong-gateway verify-receipt` checks a receipt offline against the
gateway's public key. A receipt holds the SHA-256 of the request and of the bytes the client got,
the model, the engine, the tokens and the time: it proves what the gateway sent and received, not
which weights the engine ran. Off, it costs nothing. On, a small request costs 1 µs more CPU and
a 31 KB one 25 µs more (77.6 to 102.5 µs), and one worker at full load passes 0.93x the small
requests and 0.64x the 31 KB ones. Fixed: on Windows a task whose calls all ended at once (reads
the file cache holds, sends into a socket with room) kept its worker to itself until its loop
ended, and now lets the worker's other tasks run; the HTTP/2 HPACK decoder refuses an integer
with more than four continuation octets, as other decoders do. Measured, with raw data in
`bench/results/gateway/`: in front of llama.cpp streaming every answer, giong-gateway kept
4.9 MiB and used 48.3 ms of CPU per thousand tokens (vLLM Router 28.0 MiB and 71.6 ms, Bifrost
137.2 and 146.3, Envoy AI Gateway 289.1 and 292.9, LiteLLM 520.0 and 758.7) and gave its first
answer 26 ms after its command started (133 ms to 6.5 s for the others); the latencies are level,
since the engine's own time is what a client sees. In agent sessions of 30 tool-calling turns on
two engines, routing by prompt prefix read 562 prompt tokens per answer against 1,031 (least
loaded) and 1,125 (round robin) and cut the first token's p99 from 29.0 s to 12.2 s. With twice
as many agents as engine slots, routing no longer helps (1,069 tokens per answer either way).

### Added

- **giong-gateway**: signed receipts, off by default: `Builder::receipts(Receipts::new(key,
  log_dir))` (`"receipts"` in the configuration file). Every answer an engine gives
  carries a `giong-receipt` number; once a second the gateway signs the Merkle root
  (RFC 6962 hashing) of that second's answers with ML-DSA-65, Gióng's own post-quantum
  signature. `GET /v1/receipts/{n}` gives a receipt (the SHA-256 of the request and of
  the answer, model, engine, status, tokens, time, its path to the root and the
  signature), `giong-gateway verify-receipt` checks one offline, and every signed batch
  goes to `receipts.jsonl` in the log folder. Receipt and batch numbers go on after a
  restart (`numbers.json` in the log folder). Any caller the gateway lets in can read any
  receipt by its number. New codes `GIONG-E4416` (receipts cannot
  start) and `GIONG-E4417` (no such receipt).

### Fixed

- **giong-http**: the HTTP/2 HPACK decoder refuses an integer with more than four
  continuation octets, as the h2 crate and loona-hpack do, with `COMPRESSION_ERROR` on the
  connection. It took five before, so an integer padded with zero octets read as a header
  that other decoders refuse (found by the `hpack_loona` differential fuzz target;
  [#1007](https://github.com/giong-run/Giong/pull/1007)).
- **giong** (Windows): an operation whose call ends at once on the I/O completion port
  driver (a file read the cache holds, a send into a socket with room) now takes a unit of
  the task's budget, as on the readiness drivers. A task reading a cached file in a loop
  kept its worker to itself before, and the worker's other tasks did not run until the
  loop ended ([#1016](https://github.com/giong-run/Giong/issues/1016)).

## [1.6.23] - 2026-12-17

giong-gateway is new, and published from this release: an OpenAI- and Anthropic-compatible
gateway in front of local model engines (llama.cpp, Ollama, MLX, vLLM, SGLang), as a library
and as the `giong-gateway` command that `giong serve <model>` and `giong gateway` run. It passes
both APIs through, streamed or whole, translates Anthropic requests for engines that speak only
OpenAI's API, queues requests per model, keeps a conversation on the engine that holds its prompt
cache, waits for engines that are loading a model, starts and stops engines itself, and has API
keys, rate limits per model and key, and `GET /metrics`. In front of llama.cpp it changed neither
the first token nor tokens/s beyond the noise between rounds; with two llama.cpp engines, routing
by prompt read 14-18% fewer prompt tokens per answer and cut the first token's p99 by a third; on
one CPU against a mock engine it answered 46.3k requests/s with 4.7 MiB idle (Bifrost 3.0k and
115.5 MiB, LiteLLM's proxy 61 and 478.7 MiB). Loss: a client that goes away frees the engine's
slot about one token later than it would direct (93-96 ms against 65 ms at the median). Guide:
[Serve local models to agents](docs/guides/gateway.md); method and raw data in
`bench/results/gateway/`. Also fixed: on macOS a stream write cut short by `ENOBUFS` no longer
sends part of its data twice; `giong db migrate` takes the migration lock the services from
`giong new` hold, so a file is never applied twice; `giong dev` on macOS no longer reports a
service without an address as started before its `main` ran; the MySQL `worker` template no
longer locks other jobs or deadlocks when it claims one; at `max_connections` a slow new
connection keeps its place; and a hand-over (`unstable-handoff`) paused at shutdown still moves
every connection. With `rescue_after`, an idle connection now takes 526 bytes instead of 1,506
on io_uring.

### Added

- **giong-gateway** (in the workspace, not published yet) and **giong-cli**: the
  `giong-gateway` command, run by `giong serve <model> [--engine ...] [--port N]` and
  `giong gateway [--config FILE] [--listen ADDR]`. `serve` runs one model on
  127.0.0.1:4000 behind OpenAI's and Anthropic's APIs, starting its engine on the first
  request: a `.gguf` file with llama.cpp's `llama-server`, a Hugging Face id with MLX on
  macOS, else llama.cpp (`-hf`), else vLLM, and an Ollama name with the Ollama server
  already running or `ollama serve`. An engine that is not installed is `GIONG-E4414`,
  with the command that installs it. `gateway` serves a configuration file. giong-cli
  stays free of the runtime: it runs `giong-gateway` from next to itself or `PATH`, and
  says how to install it when it is missing (new code `GIONG-E5099`). Neither command is
  a `giong mcp` tool.
  B9 (`bench/gateway-cold-start.sh`, a mock engine loading for 0, 500 and 2,000 ms):
  the first request waits 58.6, 511.5 and 2,020.6 ms through the gateway against 10.3,
  508.1 and 2,007.5 ms for the engine alone, and 267.3, 1,265.8 and 2,268.2 ms through
  llama-swap; the gateway uses 5.1 MiB idle against llama-swap's 33.1 MiB (medians).
  With an engine ready at once the gateway still adds 48 ms: it asks every 50 ms and the
  first ask comes too early.
- **giong-gateway** is published on crates.io from this release: an OpenAI- and
  Anthropic-compatible gateway in front of local model engines (llama.cpp, Ollama, MLX,
  vLLM, SGLang), as a library and as the `giong-gateway` command (`cargo install
  giong-gateway`) that `giong serve` and `giong gateway` run. The guide
  [Serve local models to agents](docs/guides/gateway.md) is on the site from this release.
- **giong-gateway**: a guide, [Serve local models to agents](docs/guides/gateway.md):
  one model in one command, several engines under one name, engines the gateway starts,
  keys and limits, watching it, and its error codes. The README now has measurements
  with a real engine and against other gateways. In front of llama.cpp (a
  Qwen3-0.6B-shaped model on 3 CPU threads) the gateway changed neither the first token
  (584 vs 577 ms) nor tokens/s (34.2 both) beyond the noise between rounds; with two
  llama.cpp engines, routing by prompt read 14-18% fewer prompt tokens per answer than
  the other policies and cut the first token's p99 by a third. On one CPU against a mock
  engine it answered 46.3k req/s, against 3.0k for Bifrost and 61 for LiteLLM's proxy,
  using 4.7 MiB idle against 115.5 and 478.7 MiB. A 30-turn agent session through it
  takes up to 0.2 ms more a turn passed through, 0.2 to 0.4 ms translated. Loss: a
  client that goes away frees the engine's slot about one token later than it would
  direct (93-96 ms against 65 ms at the median), since over HTTP/1.1 the gateway notices
  only when it next writes to the client.
- **giong-gateway** (in the workspace, not published yet): API keys of its own
  (`Builder::api_key_sha256`, `"api_keys_sha256"` in the configuration file), given as
  the SHA-256 of each key and compared in constant time. With keys, every route but
  `GET /health` needs `Authorization: Bearer KEY` or `x-api-key: KEY` (`GIONG-E4407`,
  `401`), and `Gateway::serve` listens on addresses other machines can reach; without
  keys it still serves loopback only. The client's key never reaches an engine.
- **giong-gateway**: rate limits per model and API key (`Model::rate_limit`,
  `"rate_limit"` in the configuration file): requests a minute (`GIONG-E4405`) and tokens
  a minute (`GIONG-E4406`), both `429` with `Retry-After`. A request is charged its
  prompt's estimate (a token per 4 bytes) and set right from the engine's `usage` when
  the answer ends, streamed or whole.
- **giong-gateway** (in the workspace, not published yet): engines the gateway starts
  itself. A backend with `Backend::launch(Launch::command(..))` (`"launch"` in the
  configuration file) is started when a request for its model comes and it is not
  running, waited for until its health URL answers (`Launch::start_timeout`, 5 minutes by
  default), stopped after `Launch::idle_ttl` without requests, and started again after a
  pause of 1 to 30 seconds when it exits. `{port}` in its URL gets a free loopback port
  below the ephemeral range, and a start is refused (`GIONG-E4412`) when another program
  already listens there;
  `{port}` and `{model}` are filled in its arguments and environment. Members of one
  `Launch::exclusive_group` never run at once. New codes: `GIONG-E4412` (the engine could
  not be started, or exited), `GIONG-E4413` (not ready within its start timeout) and
  `GIONG-E4414` (its command was not found). giong-mcp's `sources` shows `running` for
  each of them. On Linux a stopped engine gets `SIGTERM`, then `SIGKILL` 10 seconds later;
  on macOS and Windows, where `giong::process` is not offered, it is killed at once.
- **giong-gateway**: health checks. While an engine is set aside or loading, the gateway
  asks its health URL once a second (`/health` for llama.cpp, vLLM and SGLang,
  `/api/version` for Ollama, `/v1/models` for the others), and an engine that answers
  comes back at once, with the requests waiting in the queue, instead of after its 1 to
  30 seconds; one that had failed is still tried by one request at a time first.
- **giong-gateway** (in the workspace, not published yet): `GET /metrics`, in Prometheus'
  text format or OpenMetrics: requests by model and status class, errors by code, queue
  wait, time to first byte per engine, gaps between streamed pieces, request duration,
  tokens (input, cached, output) from the engines' `usage`, the queue, broken streams,
  and each engine's in-flight requests, slots, health and failures; with the runtime's
  worker and process families once `Gateway::serve` runs. About 170 ns of CPU per request
  and 130 ns per streamed piece.
- **giong-gateway**, **giong-mcp**: a served gateway shows its models (`waiting`,
  `broken_streams`) and engines (`in_flight`, `slots`, `healthy`, `failures`) in
  giong-mcp's `sources` tool.
- **giong-gateway**: `bench/gateway-late-binding.sh` measures the queue in the gateway
  against engines that queue for themselves, with one engine four times slower: first
  token p99 200.4 ms against 497.0 ms for a least-connections balancer and 2,053.7 ms
  for round robin (which also answered a third as many requests); the median is higher,
  138.0 ms against 101.4 ms.
- **giong-gateway** (new crate, in the workspace, not published yet): an OpenAI- and
  Anthropic-compatible gateway in front of local model engines (llama.cpp, Ollama, MLX,
  vLLM, SGLang). This first part passes both APIs through as bytes, streamed answers (SSE)
  piece by piece, checks each body strictly in one pass without building a document, gives
  each engine at most its slots and queues the rest per model (a waiting request goes to
  the first engine that frees a slot), stops the engine's work when the client goes away,
  and writes its errors in the client's API with codes `GIONG-E4400`-`E4415`. Translation
  between the APIs, API keys, rate limits, cache-aware routing, metrics and starting
  engines come next.
- **giong-gateway** (in the workspace, not published yet): routing policies
  (`Model::policy`, `"policy"` in the configuration file). `Policy::PrefixAffinity`, the
  default, sends each turn of a conversation to the engine that read the longest start of
  its prompt, which still holds it in its cache, and places a new conversation by
  consistent hashing of its first 512 bytes with bounded loads (no engine above 1.25
  times its share). Agents on four engines with a prompt cache
  (`bench/gateway-routing.sh`) got their first token after 31.8 ms at the median instead
  of 77.1 ms with `Policy::LeastLoaded`, for 3-5 µs more gateway CPU per 34 KB request; `Policy::LeastLoaded` and `Policy::RoundRobin`
  are there too.
- **giong-gateway**: an engine that cannot be reached, answers `502`, `503` or `504`, or
  breaks a stream off is set aside for 1 to 30 seconds and tried again one request at a
  time; a request it failed before anything reached the client is sent to another
  engine. With every engine of a model set aside, requests are refused at once with
  `GIONG-E4402` (`ErrorKind::NoHealthyEngine`). `Status` and `GET /v1/gateway/status`
  show each engine's `healthy` and `failures`.
- **giong-gateway** (in the workspace, not published yet): an Anthropic Messages request
  for an engine that speaks only OpenAI's Chat Completions API (MLX, plain
  OpenAI-compatible servers) is translated, and so is its answer, whole or streamed:
  system prompt, text, images, tools, tool calls and results, thinking, stop reasons and
  usage. What Chat Completions has no form for is refused with `GIONG-E4409`, naming it.
  An engine's error keeps its status, in Anthropic's form.

### Changed

- **giong-gateway** (in the workspace, not published yet): an engine that is loading its
  model is waited for instead of being set aside as failing. A `503` that says "loading"
  (llama.cpp's `Loading model`) or carries `Retry-After` keeps requests off that engine for
  its `Retry-After` (1 second without one, 10 at most), and the request waits in the
  queue, within its `max_wait`, for that engine or another: a model whose only engine is
  still loading gives `GIONG-E4404` after `max_wait`, no longer `GIONG-E4402` or the
  engine's `503` at once. giong-mcp's `sources` shows each engine's `loading`.
- **giong-http**: with `Server::rescue_after` (the `rescue` feature), idle connections now
  park as those of any `serve` do (`park_idle_after`), instead of keeping their tasks: an
  idle connection takes 526 bytes of resident memory on io_uring and 662 on epoll instead
  of 1,506 and 1,654 (10,000 idle connections, two workers; 212 and 336 without
  `rescue_after`, unchanged). A parked connection is still one another worker answers on
  while its own is held up; it then gets its task back, and its idle timeout counts from
  that answer. Method and raw data: `bench/results/rescue/` ("Idle connections").

### Fixed

- **giong-cli**: `giong db migrate` on PostgreSQL and MySQL takes the migration lock the
  services from `giong new` hold while they apply `migrations/` at start (the advisory lock
  `lock_key("giong_migrations")`, or `GET_LOCK` on `giong_migrations.<database>`), waits
  for it at most 60 seconds as they do, and skips a file a service recorded while it
  waited. Before, a `giong db migrate` that ran while a service started could apply a file
  a second time: on MySQL, or for a `-- giong:no-transaction` file, its statements ran
  twice; in a PostgreSQL transaction it failed with the file's own error
  ([#868](https://github.com/giong-run/Giong/issues/868)).
- **giong-cli**: `giong dev` counts the start of a service without an address (no `LISTEN`,
  or `--once`) from the first sign that the program's own code runs, its first line of
  output or its giong-mcp socket, and no longer from the spawn alone: it is started once it
  has run 300 ms after that. macOS checks every new program before its first run, and each
  build is a new file there, so `main` began 282 to 298 ms after the spawn on an iMac (up to
  700 ms with a test suite running): a build that failed in its start-up was reported
  `serving`, and `giong dev wait` returned before the program had begun. On macOS a program
  that prints nothing and starts no giong-mcp is waited for up to 2 s, then counts for being
  alive; elsewhere it counts 300 ms after its spawn, as before
  ([#908](https://github.com/giong-run/Giong/issues/908)).
- **giong-http**: with `Server::handoff_path` (the `unstable-handoff` feature), an old
  process no longer closes connections it was handing over when it is paused at shutdown
  for longer than `shutdown_linger` (a busy machine), nor a connection whose request takes
  longer than that to answer. The serving future ended once the linger was over, and with
  the runtime's default `shutdown_grace` of zero the hand-over ended with it. It now ends
  once every connection that can move has moved or closed (HTTP/2 and WebSocket
  connections close as before, without being waited for), or `write_timeout` after the
  linger ([#933](https://github.com/giong-run/Giong/issues/933)).
- **giong**: on macOS, a stream write that ran out of network buffers part-way no longer
  sends part of its data twice. macOS copies a send into 64 KiB chains of buffers and can
  fail the call with `ENOBUFS` after queuing the first chains; giong took `ENOBUFS` for
  "nothing sent" and tried the whole send again, so a peer got the first chains twice
  (seen as 335,404 bytes repeated in an 8 MiB transfer on a CI runner). `TcpStream` and
  `UnixStream` writes now hand macOS 64 KiB per call, which it queues whole or not at all,
  and only such a send is tried again after `ENOBUFS`
  ([#945](https://github.com/giong-run/Giong/issues/945)).
- **giong-tls**: the records it sends without waiting (key updates, session tickets,
  `close_notify`) go to macOS 64 KiB at a time too, for the same reason
  ([#945](https://github.com/giong-run/Giong/issues/945)).
- **giong-cli**: the MySQL `worker` project that `giong new --template worker --db mysql`
  writes claims a job without holding back other jobs. The claim sorted the queue's due
  jobs (`ORDER BY id`, not the order of the `jobs_due` index), so it locked every one of
  them, and at MySQL's default REPEATABLE READ it also locked the gap next to them: the
  first job of the next queue, or the end of the table where new jobs go. Other workers then
  found nothing to do while jobs were due, and claims ended in deadlocks (`ERROR 1213`). The
  claim now reads in index order (the job due longest first) on connections set to READ
  COMMITTED (`queue_config`), and locks only the job it takes; `run_next` runs a claim or
  an outcome update again when MySQL still reports a deadlock or a lock wait timeout. With
  four copies of the project's tests running at once against one server, 0 of 600 runs
  failed, against about 45% before. A project written before this keeps the old claim: to
  fix it, change `ORDER BY id` to `ORDER BY run_after, id` in `run_next`'s `SELECT` in
  `src/lib.rs`, and give its pool READ COMMITTED with
  `.session_variable("transaction_isolation", "'READ-COMMITTED'")` on the `Config` in
  `src/main.rs` ([#963](https://github.com/giong-run/Giong/issues/963)).
- **giong-gateway**: an OpenAI answer translated for an Anthropic client now gives
  `input_tokens` without the tokens read from the prompt cache, which it gives apart in
  `cache_read_input_tokens`, as Anthropic's API does; it counted them twice before.
- **giong-http**: at `max_connections`, a new connection whose first request had not
  arrived after `park_idle_after` (1 second by default) parked and was then counted as idle,
  so the next client to arrive had it closed to make room, and a slow client lost its first
  request. A connection that has received nothing is no longer marked idle when it parks,
  as `Server::max_connections` documents
  ([#936](https://github.com/giong-run/Giong/issues/936)).

## [1.6.22] - 2026-12-13

A worker with nothing to do can now answer the requests that wait behind a worker held up in one
handler: `Server::rescue_after` in giong-http, behind the new `rescue` feature (Linux, HTTP/1.1,
off by default; without the feature none of it is compiled). With one request in 1,000 computing
for 40 ms on three workers, the p99 of the short requests goes from 33.1 ms to 1.10 ms with a
look every millisecond and 0.58 ms with one every 250 µs (axum on Tokio: 30.6 ms); on two
workers from 31.0 ms to 15.2 ms. It costs something while it is on: a saturated server answers
0.839 and 0.861 times the requests per second on io_uring with one and two workers (0.985 and
0.965 on epoll), and a request takes 6 µs more CPU at 8,000 requests/s with a look every
millisecond. Not set, a server measures level with one without it. Not for HTTPS, HTTP/2, HTTP/3
or Unix sockets yet, and it stays off with the io_uring driver on Linux 6.0 and on 6.1 before
6.1.7, whose io_uring can lose a wait on a socket that two threads read from (the epoll driver
rescues there); method, raw data and limits are in `bench/results/rescue/`. The feature changes
nothing for a server that does not call `rescue_after`. Also fixed: `cargo doc` no longer
reports broken links on macOS and Windows.

### Added

- **giong-http**: `Server::rescue_after(Duration)`, behind the new `rescue` feature
  (Linux, off by default; without it none of it is compiled). A connection stays on the
  worker that accepted it, so a handler that computes or blocks for long holds up every
  other connection of its worker. With `rescue_after`, a worker that ran out of work
  answers the HTTP/1.1 requests waiting on the connections of a worker held up in one
  task, with its own copy of the handler, and gives each connection back; responses
  keep the order of their requests. With one request in 1,000 computing for 40 ms on
  three workers, the p99 of the short requests goes from 33.1 ms to 1.10 ms with a look
  every millisecond and 0.58 ms with one every 250 µs (axum on Tokio: 30.6 ms); on two
  workers from 31.0 ms to 15.2 ms. While it is on, requests are received with a system
  call each: 0.839 and 0.861 of the requests per second at saturation on io_uring with
  one and two workers (0.985 and 0.965 on epoll), and 6 µs more CPU a request at 8,000
  requests/s with a look every millisecond. Not for HTTPS, HTTP/2, HTTP/3 or Unix sockets yet,
  and off with the io_uring driver on Linux 6.0 and on 6.1 before 6.1.7, whose io_uring can
  lose a wait on a socket two threads read from (the epoll driver rescues there). Method,
  raw data and what it does not do: `bench/results/rescue/`
  ([#900](https://github.com/giong-run/Giong/pull/900)).

### Fixed

- **giong**: `cargo doc` no longer reports broken links on macOS and Windows. Six links
  to items that only Linux has (`UnixStream::send_with_fds` and `recv_with_fds`,
  `process::Child`) and one to `signal::listen`, which Windows does not have, now point to
  the item where it exists and to its page on docs.rs elsewhere
  ([#906](https://github.com/giong-run/Giong/pull/906)).
- **giong**: `spawn_compute` threads run at the workers' nice value plus 10 (19 at most) on
  Linux, as documented, instead of at nice 10 whatever the process was started at. A
  process started at `nice -n 15` as root, or with `CAP_SYS_NICE`, had its compute threads
  at nice 10, above its own workers; one started at `nice -n 5` had them only 5 below. A
  process started at nice 0 sees no change
  ([#902](https://github.com/giong-run/Giong/pull/902)).

## [1.6.21] - 2026-12-13

`giong dev --warm` can no longer end the dev server on macOS, and a Redis command is one
future again. A warm build is now a process group of its own, killed with one signal and
with no process stopped first: stopping its processes inside the runner's own group could
make the kernel send `SIGHUP` to the whole group on macOS, which ended `giong dev` and the
service. The build now also ends when its runner does, even when the runner is killed. In
giong-redis every command had gone through a second future since the cluster client
(1.6.16); without it a `GET` takes 32 instructions fewer on both drivers (6,893 to 6,861 on
io_uring, 7,335 to 7,303 on epoll). The instruction baseline rows of the database clients,
the channel and UDP echo are measurements again, each step named
(`bench/results/instr/`), and a weekly CI run lists the rows `main` has drifted from. No
API or default changes.

### Changed

- **giong-redis**: a command is one future again. Since the cluster client
  (1.6.16) every command went through a second future that only awaited the
  first; without it a `GET` takes 32 instructions fewer on both drivers
  (6,893 to 6,861 on io_uring, 7,335 to 7,303 on epoll, `bench/instr`)
  ([#891](https://github.com/giong-run/Giong/pull/891)).

### Fixed

- **giong-cli**: `giong dev --warm` stopped a warm build by stopping (`SIGSTOP`) and then
  killing its processes inside the runner's own process group. A kernel that finds a
  process group orphaned while it has a stopped member sends `SIGHUP` to every process of
  the group, and on macOS that could happen during the kill, ending `giong dev` and the
  service (seen as a unit test's process dying of `SIGHUP` on macOS 26). A warm build is
  now a process group of its own, killed with one signal and with no process stopped
  first. As Ctrl-C in the terminal no longer reaches that group, the build ends when its
  runner does, however the runner ends (also when it is killed, which left the build
  running before).

## [1.6.20] - 2026-12-12

One worker on io_uring keeps up with a busy core, and an idle one shows as idle. On Linux
6.13 and newer the kernel hands a waiting thread at most 20 to 40 deferred completions per
`io_uring_enter`; a worker now enters again while the kernel holds more back, so one worker
serving `/json` over 64 connections answers 16% more requests a second than 1.6.19 (ahead
in 14 of 18 alternating rounds) and is level with Monoio there (0.998 per round) instead of
17% behind. Still behind Monoio on one core: 16 KB answers and 1 KB uploads over 16
connections, by 4% to 6%. **Default change on Linux 6.15 and newer:** an idle worker on
io_uring is counted as idle, no longer as waiting for I/O (4 idle workers for 4 seconds:
1,599 idle ticks and 0 of `iowait`, the reverse before); `GIONG_IOWAIT=on` keeps the
kernel's default. **Behaviour change for `Builder::lifo_slot`** (opt-in since 1.6.19, off by
default): the slot takes a woken task only when it is the only one the running poll woke,
and tasks woken together run in order, so ten HTTP/2 requests at once cost 0.5% more
instructions with it instead of up to 8.7%, and batches keep their size; `yield_now` in a
loop still takes 21% more with it on. ML-DSA's AVX2 transform holds no division instruction
on Rust 1.80 to 1.85 either (the operands were public), and CI now runs the constant-time
checks on three compilers. `giong dev status` lists a panic once, whichever of its two
lines the dev server reads first.

### Changed

- **giong-tls**, **giong-quic**: ML-DSA's AVX2 transform has no division instruction when
  built with Rust 1.80 to 1.85 either. Those compilers worked out how many blocks a layer
  of the transform has with a `div` (three in all); the operands were public, the size of
  a polynomial and the layer's length, so no secret was exposed, but the rule for giong's
  own cryptography is that it holds no division at all. CI now checks that rule, and the
  constant-time run under Valgrind, on older compilers as well as the stable one
  (`scripts/ct.sh old`, `scripts/ct.sh libs`).
- **giong**: `Builder::lifo_slot` polls a woken task at once only when it is the only task
  the running poll woke or spawned (a request handed to another task, its answer). Tasks
  woken or spawned together by one poll (an HTTP/2 connection's streams, a batch of
  spawns) now run in the order they were woken, as without the slot, and what they wake
  waits until all of them have run, so a task that gathers their work (a group commit,
  giong-postgres's `batch_reads`, a connection's writer) finds all of it in one poll. Ten
  HTTP/2 requests at once on one connection now take 0.5% more instructions with the slot
  than without it (1.5% on io_uring and 8.7% on epoll before), giong-durable's group
  commit keeps its batches, and tasks spawned together start in the order they were
  spawned. A round trip between two tasks while 64 others are runnable takes 68% fewer
  instructions than without the slot (66% before).
- **giong**: on Linux 6.13 and newer, a worker on io_uring collects every completion the
  kernel has ready in one turn of its event loop. Those kernels hand over at most 20 to
  40 deferred completions per `io_uring_enter` that waits for one, so a worker with more
  busy connections than that answered part of them a turn late, and took the work left
  behind for saturation, which moved its streams to the slower single-shot receives. A
  park that brought 20 completions now enters again while the kernel flags work it held
  back. One worker serving `/json` over 64 connections answers 16% more requests a second
  than 1.6.19 (18 alternating rounds, ahead in 14; 218,411 against 184,366 in the
  benchmark lab), which puts it level with Monoio there (0.998 per round) instead of 17%
  behind; over 16 connections the p99 of 1 KB answers is 11% lower. Nothing changes on
  older kernels, on the epoll driver, or for a worker whose parks bring fewer
  completions. Measurements, the kernel trace, what was tried and dropped, and what is
  still behind: `bench/results/defer-drain/`.

### Fixed

- **giong-cli**: `giong dev status` lists a handler's panic once, with its request and its
  `file`:`line`, whichever of the two the dev server read first. The panic hook writes to
  stderr and the request's log line goes to stdout; when the log line was read first (a
  loaded machine), `recent_errors` held two entries for one panic, the first without a
  place.
- **giong**: an idle worker on io_uring is counted as idle. Linux counts a thread asleep in
  `io_uring_enter` with requests pending as waiting for I/O, and a worker always has requests
  pending, so an idle giong server showed as 100% `iowait` and 0% idle in `top`, `vmstat` and
  node_exporter (4 idle workers for 4 seconds: 0 idle ticks, 1,599 of `iowait`; now 1,599
  idle, 0 of `iowait`). giong passes `IORING_ENTER_NO_IOWAIT` where the kernel announces it
  (Linux 6.15); older kernels are entered as before. On real hardware this also ends the
  frequency boost the kernel gave every wake-up as if it followed disk I/O; that effect is
  not measured yet, and `GIONG_IOWAIT=on` keeps the kernel's default to compare
  ([data](bench/results/iowait/README.md),
  [#883](https://github.com/giong-run/Giong/pull/883)).

## [1.6.19] - 2026-12-12

A new TCP connection on epoll makes fewer system calls, and a request handed between tasks
can finish within one turn. On the epoll driver a short-lived connection costs 15 system
calls instead of 19 (no `ioctl` to make a socket non-blocking, a connect checked with one
call instead of two, no empty first receive), 1.86% fewer instructions per connection;
io_uring is unchanged. `Builder::lifo_slot` (off by default, costs nothing off) polls a
task right after the task that woke it, as Tokio's LIFO slot does: a round trip between
two tasks over channels while 64 others are runnable takes 66% fewer instructions, 12%
fewer with nothing else runnable. Its losses, stated in its docs: `yield_now` in a loop
takes 21% more instructions with it on, ten HTTP/2 requests at once on one connection 1.5%
more on io_uring and 9% more on epoll, and batches gathered from tasks spawned together get
smaller. No default changes.

### Added

- **giong**: `Builder::lifo_slot(bool)`, off by default: a task woken (or spawned) by the
  task a worker is polling is polled right after it, instead of behind every task already
  in the run queue, at most three times in a row, as with Tokio's LIFO slot. For
  request/response services with long run queues: a round trip between two tasks while 64
  others are runnable takes 66% fewer instructions, and 12% fewer with nothing else
  runnable. It changes the order tasks run in: leave it off for multiplexed connections
  (ten HTTP/2 requests at once on one connection take 1.5% more instructions on io_uring,
  9% more on epoll), and for code that gathers the work of tasks spawned together into one
  batch (a group commit, giong-postgres's `batch_reads`), whose batches get smaller. Off, it costs nothing. `GIONG_LIFO_SLOT=1` turns it on in every
  runtime whose builder does not set it, for tests and benchmarks
  (`scripts/check.sh fallback lifo`).

### Changed

- **giong**: a TCP connection on the epoll driver costs 15 system calls instead of 19 on
  Linux. Sockets giong makes or accepts there are made non-blocking from the start instead
  of with an `ioctl` each (a socket from `from_std` or `from_raw_fd` still gets one), a
  connect ends with a second `connect` instead of `getsockopt` and `getpeername`, and a new
  client stream skips the receive it would make before any data could have come. Errors
  and results are as before; io_uring and the other systems are unchanged.

## [1.6.18] - 2026-12-11

The runtime's core does less work per event, and `giong dev` becomes a tool an agent can
wait on. On epoll a TCP round trip takes 9.8% fewer instructions and an HTTP/1.1 request
6.4% fewer; io_uring handles completions in place (TCP -4.0%, HTTP/1.1 -2.1%, database
queries two kernel entries instead of three). A task's waker now lives in its own block
(a burst of spawns makes 0.04 allocations per spawn instead of 0.49; 1,000 to 128,000
tasks woken at random 5 to 8.5% faster), a wake on the task's own worker takes no atomic
read-modify-write (`yield_now` 3 to 0, a two-task `mpsc` round trip 21 to 12; instruction
counts of `yield` and `channel` rise 1.9% while their wall time falls), and an idle
connection holds 16 bytes less. Five bugs are fixed: a task aborted while its future
panics in `Drop` no longer leaves its `JoinHandle` waiting for good, `interval` with a
huge period no longer panics, `Notify::notify_one` racing `notify_waiters` no longer loses
a wake-up, `Semaphore::acquire_many(0)` no longer waits, and a giong-http HTTP/3
client request that must wait for the handshake no longer gets `425 Too Early` when a
request started after it went out in 0-RTT data. For agents, `giong dev wait`
returns once the files as they are now serve or have failed, `giong dev status` lists the
last panics with their request, `giong dev logs --follow` streams the output, `giong dev
--warm` (off by default) prepares `giong check` and `giong test` in the background, and
Postgres and MySQL projects from `giong new` apply their migrations at start under a
database lock. giong-postgres and giong-redis gain a `tls` feature, on by default: without
it a project builds 28% faster in debug and a remote host is never reached in clear text
unless asked. Behaviour changes: giong-web refuses a `:name` route segment with
`GIONG-E1201` (write `{name}`), `giong mcp`'s tools take named parameters (`words` is
deprecated), `giong dev` no longer restarts for an identical binary, and `giong fix`
refuses a repository without a commit.

### Added

- **giong-cli**: `giong dev logs --follow` (`-f`) prints the service's last lines, then
  every new one as it comes, until Ctrl-C or `giong dev` stops; the log moving to
  `.giong/dev.log.1` at 16 MB loses and repeats no line. With `--json` it prints one
  `{"event": "line", "line": ...}` object per line, then the report. It is not a tool of
  `giong mcp` (it does not return).
- **giong-cli**: `giong dev status` (text and `--json`) has two new fields:
  `recent_errors`, the last 5 panics of the build that serves, read from the service's
  output, each with its message, `file`, `line` and `column`, and the request (`method`,
  `path`, `route`, `request_id`) when giong-web's `Logger` logged the `500` it answered
  with; and `warnings`, the `count` of the last build's compiler warnings and the `first`
  5. An agent whose request got a `500` no longer has to search `giong dev logs` for the
  panic.
- **giong-cli**: `giong dev wait [--timeout S]` returns once the build of the files as they
  are now serves, or has failed: exit status 0 with the status's document, or 1 with the
  compiler's errors or the service's failure. An agent saves, runs `giong dev wait --json`,
  then sends its requests, and no longer gets answers from the build before its change
  (right after a save, `giong dev status` could still say `serving` for the old code). The
  runner looks at the files the moment it is asked, so a save made just before counts.
  No `giong dev` running is `GIONG-E5057`, and a build that takes longer than `--timeout`
  (120 s) is the new `GIONG-E5029`. It is also an action of the `dev` tool of `giong mcp`,
  and the agent files `giong ai init` writes tell agents to use it after each edit.
- **giong-cli**: when a save builds a binary identical to the one that serves and
  `giong dev` keeps that build serving, it now also prints the `ready` event (with
  `"kept": true`; a new build's has `"kept": false`), so an agent that follows the
  `--json` events after a save gets `ready` either way. Before, it got `built` and a
  `note` only.
- **giong-cli**: `giong dev --warm` (off by default). Once a build serves and nothing has
  changed for a second, the runner runs what `giong check` and `giong test` build first
  (`cargo clippy --workspace --all-targets`, or `cargo check` without clippy, then `cargo
  test --no-run` with the variables of `.env`), with the same arguments, environment and
  target directory, in the background at low priority (`nice -n 19`; below normal on
  Windows), so the next `giong check` and `giong test` find their work done. A save stops
  the warm build at once, with every process it started, before the save's own build;
  nothing warms while a dev build runs, and each state that serves is warmed once. Its
  output is thrown away (a failure is silent: `giong check` reports it), and
  `.giong/dev.json` and `giong dev status --json` carry its state in `warm` (`state`:
  `idle`, `running`, `done`, `failed` or `cancelled`; `step`; `took_ms`), `null` without the
  flag. It works with `--background`; `--once` ignores it. `giong check` and `giong test`
  ask a warm build that runs to stop before they start cargo, rather than wait behind a
  build at low priority (measured without this, on a busy machine, `giong check` waited over
  14 minutes), and it starts again once the runner is idle, keeping what it finished. On a
  `giong new` web project with SQLite, the first `giong check` and `giong test` of a
  session, 30 s after `giong dev --background`, took 0.17 s and 0.31 s instead of 11.1 s and
  14.1 s; after an edit, 10 s after `giong dev wait`, 0.18 s and 0.32 s instead of 0.42 s
  and 1.03 s. Run at once they take as long as before; the cost is CPU when nothing uses the
  result (2.3 s per save on that project).
- **giong-postgres**: a `tls` feature, on by default, holds TLS (giong-tls and rustls):
  `Tls::Verify`, `TlsConnector` and the `sslmode`s that ask for it. A service that reaches
  PostgreSQL only over a Unix socket, on this machine or on a network it trusts can build
  with `default-features = false`: the project `giong new --db postgres` writes then builds
  from clean in 28% less time in debug. Without the feature, `sslmode=require`,
  `verify-ca`, `verify-full` and `sslrootcert` are refused when the URL is read, and a TCP
  connection to anything but a loopback address without `sslmode=disable` when it opens,
  both with `GIONG-E3001` naming the feature; a remote host is never reached in clear text
  unless the configuration says so. `sslmode=prefer` and `allow` stay refused. With default
  features nothing changes.
- **giong-redis**: a `tls` feature, on by default, holds TLS (giong-tls, rustls and *ring*):
  `Tls::Verify`, `TlsConnector` and `rediss://`. With `default-features = false`, a
  `rediss://` or `rediss+sentinel://` URL fails with `GIONG-E3201` naming the feature;
  everything else works as before. With default features nothing changes.

### Changed

- **giong-cli**: SHA-256 (image layer digests, migration checksums) reads its input in place
  instead of copying it first: `giong image` peaks lower by the size of the layer (29 MiB
  less for a 30 MB input), and hashing is about 20% faster.
- **giong-cli**: the command's sorts share one compiled sort instead of one per kind of list:
  the Linux binary is 113 KB (2.8%) smaller, and the `giong dev` runner's resident memory
  0.14 MB lower.
- **giong-cli**: the prebuilt binaries on GitHub Releases are stripped of their symbol table:
  382 KB (9.5%) smaller on x86-64 Linux. Panic messages keep file and line; `RUST_BACKTRACE=1`
  output loses function names. The embedded crate list for `cargo audit bin` stays.
- **giong-cli**: on Linux `giong dev` learns of a save from the kernel (inotify) instead of
  looking at the files every 250 ms, and starts the build once the files have been quiet
  for 30 ms after every written file was closed or renamed into place (120 ms while one is
  still open for writing), so an editor's "save all" or a formatter's rewrite is still one
  build. From the save to the "changed" event went from a median of 307 ms to 32 ms, and
  from the save to the new build's first response on a `giong new` project from 1314 ms to
  965 ms (21 saves each, interleaved, on a loaded 4-vCPU machine;
  `bench/results/dev-loop`). Everything is still looked at every 2 s in case an event was
  missed. It keeps polling on macOS and Windows, on network file systems (NFS, SMB, 9p,
  FUSE), when the inotify watches are used up (a note names `fs.inotify.max_user_watches`),
  and with `GIONG_DEV_WATCH=poll`; the `watching` event says which (`watch`).
- **giong-cli**: `giong dev` takes `LISTEN` from `.env.example` when neither `--listen`,
  the environment nor `.env` has it (not with `--once`), as in a project fresh from
  `giong new`, which has no `.env`. It then hands the socket down to each build, so a save
  no longer closes the port while the old build stops: on such a project, 0 failed
  requests over 20 saves under 16 looping clients instead of 2,055 refused, and the save
  to the new code's first response went from 1013 ms to 608 ms (median of 21;
  `bench/results/dev-loop`). `giong dev status` shows the address. A value there that is
  not an IP address and port is left aside with a note.
- **giong-cli**: `giong env init --json` says why it wrote nothing when `.env` already exists:
  `data.reason` is `"exists"` next to `"written": false`.
- **giong-cli**: the PostgreSQL and MySQL services `giong new` writes (`web` and `worker`)
  apply every file of `migrations/` when they start, in order, each once, as the SQLite
  service does, recording each in `giong_migrations` exactly as `giong db migrate` does
  (version, name, SHA-256), so the command and the service each skip what the other
  applied. Before, they ran only `0001_init.sql`, every time, and a migration added with
  `giong db new` waited for `giong db migrate`. Copies that start at once, replicas of a
  deployment, take turns through a lock in the database for the whole step (a PostgreSQL
  advisory lock on a connection of its own, MySQL's `GET_LOCK`), waiting at most 60 s
  with an error that says who holds it, so each file runs once. On PostgreSQL each file
  runs in a transaction with its record (a `-- giong:no-transaction` file statement by
  statement, as psql runs it); on MySQL, which commits DDL as it runs, a file is recorded
  after its last statement succeeded. An applied file that changed stops the start with
  `GIONG-E5043`, and a failing file with `GIONG-E5044` (the SQLite service's messages now
  carry the same codes). The step costs about 3.6 ms more than the statements it replaces
  on PostgreSQL (10.7 ms against 7.2 ms, median of 11, a new connection included) and
  0.4 ms more on MySQL (3.9 ms against 3.5 ms) when nothing is pending. Without `psql` or
  `mysql` installed, `giong db migrate` and `giong db status` now say that such a
  project's service applies the migrations itself.
- **giong-cli**: the worker `giong new --template worker` writes reads its jobs and writes
  its log lines with giong-json, which giong-mcp already brings, instead of serde_json: a
  clean debug build of the timer worker took 8.60 s instead of 9.71 s (median of 6,
  interleaved), the PostgreSQL and Redis workers about the same (12.05 s against 12.36 s,
  11.75 s against 11.93 s). The keys of a log line now come in the order written
  (`{"event":..,"detail":..}`).
- **giong-cli**: `giong mcp`'s tools take named parameters, so an agent no longer has to know
  the order of a command's words: `explain` takes a required `code`
  (`{"code": "GIONG-E5009"}`); `dev` an `action` (`status`, `logs`, `stop`, `wait`) and an
  integer `lines`; `db`, `env`, `record` and `cache` an `action` from their subcommands, with
  `name` for `db new`, `exchanges` for `record show` and `save`, and `dirs` for
  `cache share`. This changes the tools' input schemas. What each tool may do is unchanged:
  an action its policy refuses is refused as before. A call with arguments a tool does not
  take is refused with the parameters it takes, and its JSON-RPC error carries
  `data.code: "GIONG-E5000"` and the command's usage.
- **giong-mcp**: the `web` feature no longer depends on giong-web. giong-web hands the
  route lists of its live apps to giong-mcp through a hidden hook in giong
  (`giong::observe::register_route_lists` and `route_lists`, internal to the workspace and
  outside the semver promise), so giong-mcp compiles beside giong-web instead of after it.
  A clean debug build of a new web project with `--db none` is about 0.7 s (8%) faster:
  8.90 s to 8.14 s in the quietest of three interleaved batches, -0.74 s per round over
  all 22 rounds (4 vCPU; `bench/results/devkit/mcp-without-web-2026-12-10/`). A SQLite
  project waits for its bundled SQLite instead and builds no measurably faster. The
  `routes` tool answers the same text as before, and a service without giong-web gets the
  same empty list and note. Keep giong-web as new as giong-mcp: an older giong-web
  registers nothing, and the tool then lists no app.
- **giong-cli**: `giong mcp`'s tool list is about 40% smaller: each tool's description is now
  the command's summary, what the tool may read and write and what it never does, and
  "Run `giong <command> --help` for details", without the usage paragraph; a flag's schema
  description leaves out its default. The raw `tools/list` line went from 26,300 to 15,617
  bytes read-only and from 32,317 to 19,316 with `--allow-writes`, the new named parameters
  included. The usage is not lost: a
  call with arguments a tool does not take is refused (-32602) with the command's usage in the
  error's `data.usage`.
- **giong**: the epoll driver tests inline whether a descriptor is registered already
  (every socket operation asks), and no longer drains empty lists of waiting tasks for
  every event or calls out to look for blocking-thread results on every wait; a worker
  with timers armed looks at the timer wheel on a turn only once its next check time has
  passed (one comparison instead of a call that built and dropped an empty list). On
  epoll a TCP round trip takes 9.8% fewer instructions, a UDP one 8.4%, an HTTP/1.1
  request 6.4%, giong-redis commands 6.4% and giong-web routes 4.7%; on io_uring
  HTTP/1.1 requests 1.0% and giong-redis commands 1.9%. Cases without timers are
  unchanged (callgrind, `scripts/instr.py`).
- **giong**: a spawned task keeps its result for its `JoinHandle` in 16 fewer bytes (32
  instead of 48 for a task without output): 16 bytes less heap per idle connection
  (`idle-http1` -1.5%, `idle-h2` -0.7%, both drivers; callgrind,
  `scripts/instr.py`).
- **giong**: a spawned task's waker state lives in the task's own block, as a header in its
  first cache line, instead of in a reference-counted allocation of its own: a wake-up and
  the poll after it touch one place fewer. Instructions per operation: `spawn` -1.2%,
  `channel` -0.9%, `tcp-echo` -0.3 to -0.4%, the database cases -0.3 to -0.5%, the others
  within 0.2%; with 2,000 tasks woken in a random order, 0.6 fewer L1 data misses per
  wake-up and poll in callgrind's cache simulator (-7%), and a burst of 2,000 spawns makes
  0.04 allocations per spawn instead of 0.49 (no pool of spare waker states, capped at 1,024,
  any more). An idle connection holds 16 bytes and one allocation less; with 1,000 to
  128,000 tasks woken in a random order on one worker a wake-up and poll takes 5 to 8.5%
  less time (`bench/prefetch.sh`, cloud VM). A waker kept after its task finished no longer wakes the task that takes the
  finished task's slot next. A waker kept that long now holds the task's block (its future
  already dropped) instead of 64 bytes.
- **giong**: the io_uring driver handles each completion straight from the completion
  ring instead of copying every batch into a scratch list first (the 4 KiB list per worker
  is gone), and a busy event loop no longer enters the kernel only to submit queued
  receives: they go with the next submission, at most four polls later. A TCP round trip
  takes 4.0% fewer instructions, a UDP one 3.4%, an HTTP/1.1 request 2.1%; giong-redis,
  giong-postgres and giong-mysql queries make two `io_uring_enter` calls instead of three
  (redis-get -2.0%, postgres-query -3.1% wall clock on a loopback benchmark).
- **giong**: waking a task on its own worker takes no atomic read-modify-write any more:
  the wake-up sets a flag only that worker reads, with a plain store, while wakers on other
  threads keep the atomic swap they need. The event loop also looks at its doorbell with a
  plain load before swapping it, the `block_on` future is polled with a borrowed waker as
  spawned tasks are, and an `mpsc` receiver (unbounded and bounded) that finds its channel
  empty waits without taking the channel's lock when the waker it stored is still there.
  Atomic read-modify-writes per operation (counted with callgrind and objdump, both
  drivers): `yield_now` 3 to 0, `spawn` and await 6 to 2, a round trip between two tasks
  of one worker over `mpsc` channels 21 to 12, `tcp-echo` 24 to 19, an HTTP/1.1 request
  20 to 15. Each costs about 20 to 40 cycles on x86, which instruction counts do not
  show: those rise slightly instead (`yield` +6, +1.9%; `channel` +26, +1.9%; `spawn` +7,
  +0.8%; the other cases +0.3% or less). A task woken from its own worker and from another thread between
  two polls may now be polled once more than it needed.
- **giong-cli**: the agent skill `giong ai init` writes points at `giong::sync` (locks,
  semaphores, `watch`, `broadcast`) instead of Tokio's `sync` module, `giong::time::interval`,
  giong-http's WebSocket, and giong-web's metrics, rate limits, JWT, multipart and OTLP
  middleware ([#834](https://github.com/giong-run/Giong/pull/834)).
- **giong-cli**: in text output, a finding repeated at three places or more (one misplaced
  `use` gave sixteen `E0753` errors, about 300 lines) is shown once in full, followed by
  `The same 15 more times:` and where the others are. The JSON document still lists every
  finding.
- **giong-web**: a route pattern with a segment that is `:` followed by a parameter name,
  such as `/hello/:name`, now panics where the route is added with `GIONG-E1201`:
  "segment `:name` is plain text here; a parameter is written `{name}` (`/hello/{name}`)".
  Other routers (Express, axum before 0.8) write a parameter that way, and agents carry
  the habit over, but giong-web read the segment as plain text: the route was added
  without complaint and answered only a request for the literal path `/hello/:name`, so
  `/hello/ana` got a `404` with no hint why. A `:` anywhere else in a segment stays plain
  text (`/a:b`, `/:`, `/:1`, `/::name`), and the router's documentation now says exactly
  which spelling is refused. A service that really serves a literal `:name` segment can
  no longer route it with plain text; a parameter (`/hello/{name}`) that checks the value
  does the same.
- **giong-cli**: a web project on SQLite (`giong new`'s default) compiles the bundled
  SQLite at `-O2` instead of `-O3` in release builds
  (`[profile.release.package.libsqlite3-sys] opt-level = 2` in its `Cargo.toml`). The C
  amalgamation was the longest step of `cargo build --release`: a clean release build of a
  new project took 55.9 s and now takes 48.3 s (median of 3, 4 vCPU), the binary is 9%
  smaller, and a SQLite workload of inserts, point reads, a `GROUP BY` scan and updates ran
  as fast (1.235 s against 1.217 s of CPU, within the noise). Existing projects can add the
  two lines themselves.

### Deprecated

- **giong-cli**: the `words` argument of `giong mcp`'s tools that now have named parameters.
  It is still accepted alone and does what it did; given together with the named parameters
  it is refused as a usage error (`GIONG-E5000`).

### Fixed

- **giong-cli**: `giong cache` says "just now" only for a build less than a minute old; a build
  of 60 to 119 seconds ago read "just now" too.
- **giong-cli**: `giong check` reports cargo's own warnings about a manifest, such as
  `unused dependency serde_json` (`cargo::unused_dependencies`, Cargo 1.100), as
  `GIONG-E5023` warnings at the `Cargo.toml` line. Cargo writes them as text, not JSON, and
  `giong check` said "No problems found" while `cargo build` showed them.
- **giong-cli**: `giong dashboard` without `--port` serves on the first free port of 7700 and
  the nine after it, as `giong dev --ui` does, instead of failing with `GIONG-E5053` when 7700
  is taken. `--port N` still takes that port or fails.
- **giong-cli**: a `giong db up` whose container never starts (a pull refused by Docker Hub's
  rate limit, a bad image) removes the volume it made for it. The next `giong db up` used to
  refuse that volume as data "whose password is no longer known (.giong/db.json was removed)"
  until `giong db down --volumes`. A pull refused with `429 Too Many Requests` now suggests the
  same official image from `mirror.gcr.io/library/`.
- **giong-cli**: `giong record list`, `show` and `save` read only `.giong/dev.log`, so the
  requests recorded before `giong dev` moved the log to `.giong/dev.log.1` (at 16 MB) could
  no longer be listed or saved. They now read `dev.log.1` first, then `dev.log`, numbering
  the exchanges from the oldest kept.
- **giong-cli**: `giong dev` restarted the service on every save, also when only a README,
  a file under `docs/` or `tests/`, or a comment changed and the binary came out the same,
  losing the service's state each time. It now keeps the build that serves when cargo's
  new binary has the same bytes and nothing else changed that a service could read while
  it runs (`.env`, a template, a static file or a migration read at start-up still
  restart it); a note says so.
- **giong-cli**: right after a save, `giong dev status` said `serving` while the old build
  still answered: until the files settled (up to 2 s while a file was still being
  written), while the build store's pass stopped, and between the end of the build and the
  start of the new one. It now says `building` from the moment the change is seen until
  the new build starts (`starting`) and serves.
- **giong-cli**: `giong dev stop` stopped the project's database container from
  `giong db up`, but the next `giong dev` did not start it again: the service failed at
  start-up (`GIONG-E3002`, then `GIONG-E5017` with advice to fix the code). `giong dev`
  now starts again, with `giong db up`, the containers `giong dev stop` stopped (they stay
  listed in `.giong/processes.json`), and a service that stops because its database does
  not answer or its `DATABASE_URL` or `REDIS_URL` is not set is told to run `giong db up`.
- **giong-cli**: `giong dev`'s failure findings now carry `file`, `line` and `column`, as
  `giong check`'s do: the first compiler error's for a build that failed, the panic's for a
  service that panicked, whose title is now the panic's message instead of "the service
  stopped with status 101". Their last lines, and `giong dev logs` for people, keep only
  the project's own frames of a backtrace (`.giong/dev.log` and `logs --json` keep every
  line), so the message no longer scrolls away under a hundred frames. `giong dev logs`
  also gives the compiler's errors when the last build failed, as `giong dev status` does.
- **giong-cli**: `.giong/dev.log` grew without bound while `giong dev` ran (60 MB after a
  5 s `giong bench` against it), and everything that reads it slowed down with it. Past
  16 MB its older part now moves to `.giong/dev.log.1`, replacing the one before, and
  `giong dev logs` reads into it when the new file has fewer lines than asked for.
- **giong-cli**: for a service with no address known to `giong dev` (the `worker`
  template, which serves nothing), `giong dev status` said it "serves at the address the
  service chose"; it now says that `giong dev` runs the service. The JSON is unchanged.
- **giong-cli**: a service that failed its first start and then started, once `giong db up`
  or an edit had put what it needed into `.env`, kept showing `0 restarts` in
  `giong dev status`. A start after any earlier one, failed or not, now counts.
- **giong-cli**: files that changed again after `giong dev` had waited 2 s for a save to
  settle were built but left out of the change's list, so a change to `.env` followed by
  one to the code in that window could restart the old binary without building.
- **giong-cli**: `giong dev` counted a program with no address as started once it was still
  up 300 ms after it began, so a service whose `main` panicked could be reported
  `serving` (and `giong dev --background` returned 0) while its panic hook was still
  printing, as seen on a slow Windows runner. A `thread 'main' panicked at` line in the
  service's output now means it has not started: `giong dev` waits for it to exit and
  reports the panic. A service that catches such a panic still starts: at once when it
  accepts or binds after the panic, at `--ready-timeout` at the latest.
- **giong-cli**: with the sockets `giong dev` hands down, the old build kept taking new
  connections for the 200 ms in which `giong dev` watches a new build after it binds, so
  clients got old code after the new code had already answered: 8,914 such responses over
  20 saves with 16 clients looping on a `giong new` project, against 20 now (in 2 of the
  20 saves; `bench/results/dev-loop`). The old build is now told to stop accepting as soon
  as the new one binds; it still finishes what it took, the 200 ms watch for a build that
  binds and then fails is unchanged, and no request failed in either run. Without the
  hand-off, `giong dev` also sees the old build exit within 5 ms instead of 20 ms before it
  starts the new one.
- **giong-cli**: `giong doctor` no longer warns (`GIONG-E5014`) that the port in `.env` is in
  use when the project's own `giong dev` serves there. When another process holds it, the fix
  names that process (and its project when it is another `giong dev`), as `giong dev` does,
  rather than suggesting `ss -ltnp`.
- **giong-cli**: `giong doctor`'s text starts with what it checked (the Rust version, the
  system and its I/O driver, CPUs, the open-files limit, the project and its giong release),
  so "nothing wrong" no longer reads like "nothing looked at"; the JSON document already had
  these. `giong doctor --help` names `--offline` in its usage line.
- **giong-cli**: the fix of `GIONG-E5058` (the service's giong-mcp has no `routes` tool) names
  the command's own release (`giong-mcp = { version = "1.6", features = ["web"] }`) rather
  than 1.5, and says that a gRPC service has no giong-web routes to list.
- **giong-cli**: `giong env check` no longer asks to add `GIONG_RECORD_*` keys to
  `.env.example`: they hold the secrets of recorded requests for `giong record replay`, which
  the service never reads and others should not be told to set.
- **giong-cli**: `giong explain E0425`, a Rust compiler code that giong itself prints (`[E0425]`
  in `giong check`), answers with `rustc --explain E0425` instead of "GIONG-E0425 has no page".
  A giong page of the same number still wins, with a line on how to get the compiler's. The fix
  for a code from a newer release says `giong upgrade --self` rather than
  `cargo install giong-cli`.
- **giong**: the `JoinHandle` of a task aborted while its future panics in `Drop` now resolves (to `JoinError::Panic`, as for a future that panics while dropped after finishing); it used to stay unfinished, and an await on it waited for good.
- **giong-http**: with HTTP/3 early data on, a request that must not go out in 0-RTT data
  (a POST, or any request with a body) that started before a GET on a resumed connection
  got `425 Too Early` from a server that takes early data. It opened its stream at once and
  waited for the handshake to write it, so its stream took a lower number than the GET's,
  which went out in 0-RTT data, and the server counted the lower stream as opened early too
  (RFC 9000, section 3.2). It now waits for the handshake before it opens its stream. No
  request went out in early data that should not have.
- **giong**: `time::interval` with a period too long for an `Instant` (such as `Duration::MAX`, for a timer that never ticks again) no longer panics on its second tick or on `reset`: the next tick saturates thirty years ahead, as `sleep` does.
- **giong**: a `sync::Notify::notify_one` that runs while a `notify_waiters` on another thread is under way no longer spends itself on a waiter that call already notified: it goes to the next waiter or is kept as a permit, so a waiter that queued meanwhile is not left waiting.
- **giong**: `Semaphore::acquire_many(0)` succeeds at once while other tasks wait, as documented; it used to queue behind them.
- **giong-cli**: `giong fix` writes nothing while the code does not compile. It used to apply
  the suggestions of a failed build, turning every `//!` into `//` after a misplaced `use`
  (rustc's E0753) and `if v.len() == 0 {}` into `v.len(); 0;`, and only then report
  `GIONG-E5081`. A round of fixes after which the code no longer compiles is now taken back.
  It also counts files git does not track, and a repository without a commit (as `giong new`
  leaves it), as changes that are not committed (`GIONG-E5080` unless `--allow-dirty`), since
  git could not restore them.
- **giong-cli**: the `web --db none` and `web --db redis` projects of `giong new` no longer
  list serde_json as a dependency they never use (cargo warned `unused dependency` in
  their builds); the `--db none` tests, which read JSON answers, have it as a
  dev-dependency.
- **giong-cli**: the SQLite service `giong new` writes applies every file of `migrations/`
  when it starts, in order, each once, recording it in `giong_migrations` exactly as
  `giong db migrate` does (version, name, SHA-256), so the two take turns and an applied
  file that changed is refused by both. Before, it ran only `0001_init.sql`, and a migration
  made with `giong db new` needed the `sqlite3` shell, despite "nothing to install". The
  files are built into the binary by a small `build.rs`, so `giong image` and the
  Dockerfile's container apply them too; a file with no statement yet waits. Without the
  `sqlite3` shell, `giong db migrate` and `giong db status` now say that such a project's
  service applies the migrations itself.
- **giong-cli**: the docs of a gRPC project no longer say to try it with curl, which cannot
  call gRPC: its README shows the `grpcurl` lines (the service has reflection on) and the
  generated client, and the `AGENTS.md` that `giong ai init` writes tells an agent to call
  it with `grpcurl`; for a project that serves nothing, such as a worker, it points at
  `giong dev logs` instead.
- **giong-cli**: the timer worker `giong new --template worker` writes logs a `start` line
  at once instead of first at its first tick (10 s later by default), and its
  `.env.example` lists `INTERVAL_SECS`, which `src/main.rs` documented but `.env.example`
  left out; the queue workers' `.env.example` lists `QUEUE` (and `POLL_MS`), commented out.
- **giong-cli**: every project `giong new` writes passes `cargo fmt --check` and
  `cargo clippy -- -D warnings` again (the timer worker's `map_or(true, ..)`, an unused
  import in the PostgreSQL and MySQL workers' tests), and the PostgreSQL worker's tests no
  longer fail now and then on a fresh database, where two of them created the tables at
  once.
- **giong-cli**: an option a `giong mcp` tool does not have, such as `dev` with
  `{"args": ["logs"]}`, is refused with the parameters the tool takes.
- **giong-cli**: the README and `giong help` no longer say that `giong mcp` serves every
  command as a tool. `test` is deliberately not one (it runs the project's own code), nor are
  `new`, `ai`, `dashboard`, `help` and `version`; the README now says which commands are tools
  and which only with `--allow-writes`.
- **giong-cli**: a misspelt subcommand of `giong db`, `giong env`, `giong cache` and `giong ai`
  gets a did-you-mean (`giong db stats`: "did you mean giong db status?"), as misspelt
  commands and flags already did.
- **giong-cli**: a failing test's `GIONG-E5083` finding has the `file`, `line` and `column`
  where it panicked (`panicked at tests/service.rs:81:9`), and its fix runs the test again
  through `giong test --quick -- <name> -- --nocapture`, which reads `.env`, instead of bare
  `cargo test`. The second run (epoll) streams only its progress and results, so the output of
  each failure is no longer printed twice before the summary.

## [1.6.17] - 2026-12-09

A service can now stay under its container's memory limit instead of being killed, and
three more Tokio-ecosystem pieces are built in. `Builder::memory_limit` (off by default)
watches the cgroup's working set and memory pressure and backs off step by step: under
allocation attacks in 64-256 MiB containers, 42 of 54 runs survived with it against 23 of
54 without (ramps and mixed loads 36/36 against 23/36), floods survived 24/24 both ways.
Bursts that take 1.5 times the limit at the same instant still kill 12 of 18 runs, well
behaved clients get about 1% of their rate during an allocation attack, and an io_uring
connection flood at 64 MiB keeps 0.27 of the normal rate against 0.65 without the limit.
giong-web's `otlp` feature sends one OpenTelemetry span per request over OTLP/HTTP (10,946
instructions per unsampled request, 15,514 sampled, against 9,822 with an empty
middleware), and giong-mysql gains `Client::query_sets` for every result set of a stored
procedure and, with the `stream` feature, rows streamed in about 256 KiB of memory. No
default changes.

### Added

- **giong**: `Builder::memory_limit(bytes)`, off by default: the runtime keeps the process
  under a memory limit (`0`: its cgroup's, a container's `--memory`) by pressure, without
  counting allocations. A thread of the runtime reads the cgroup's working set (use less
  inactive page cache; for a limit in bytes, also the process's resident memory) and PSI
  memory pressure, every 50 ms, every 5 ms once half the limit is used and every millisecond within 10% of it, and walks a ladder: at 20%
  left or 10% pressure the workers give back the memory they keep for reuse, at 10% servers
  pause connections that hold part of a request, at 5% they refuse new work (`GIONG-E0082`),
  at 2% and rising they close the connection holding the most request bytes (`GIONG-E0083`).
  The thresholds keep twice the largest recent burst of growth in reserve, so requests that
  each take a large share of the limit are refused early enough.
  Each change of stage is one JSON line on stderr. `Handle::memory()` returns
  `observe::Memory` (limit, use, pressure, `observe::MemoryStage`). `memory_limit(0)`
  without a cgroup limit fails with `GIONG-E0084`.
- **giong-http**: under the runtime's memory limit, servers refuse new connections and
  requests (`503` with `Retry-After: 1`, `REFUSED_STREAM`, `H3_REQUEST_REJECTED`), pause
  HTTP/1.1 connections that hold part of a request, and close the paused connection holding
  the most, at most every 100 ms in the process.
- **giong-mcp**: `overview` shows the memory limit, use, pressure and stage, and warns past
  `normal`; its own server keeps answering near the limit.
- **giong-mysql**: `Client::query_sets` returns every result set of a statement, in order,
  as `Vec<Vec<Row>>`: the `SELECT`s of a stored procedure, which `query` reduces to the
  first. A set with no rows is an empty list, so the sets keep their positions; statements
  that return no rows give no set. `max_result_size` bounds all the sets together. From a
  pool, run it on a connection of the task's own (`pool.get().await?.query_sets(..)`),
  since the pool's shared connections refuse `CALL`.
- **giong-mysql**: with the new `stream` feature (off by default), `Client::query_stream`
  and `Transaction::query_stream` return a `RowStream` that hands out a statement's rows
  as they arrive, instead of collecting them all up to `max_result_size`. The client keeps
  at most about 256 KiB of rows not yet taken and stops reading from the server until they
  are, so memory stays bounded and a slow consumer holds the server back. Errors while the
  statement runs come after the rows before them; a stream dropped early leaves the
  connection usable, and inside a transaction stops the commit. The session fuzz harness
  streams too.
- **giong-web**: feature `otlp`, `middleware::Otlp`: one OpenTelemetry span per request
  (OpenTelemetry's HTTP server attributes, `5xx` and dropped requests marked as errors with
  their giong code), sent to a collector as OTLP over HTTP with protobuf through giong-http's
  own client. W3C `traceparent` and `tracestate` are read strictly and continued, and
  `Req::trace` gives the handler the ids and the `traceparent` to pass on. `Otlp::from_env`
  reads the standard `OTEL_*` variables (endpoint, headers, timeout, service name, resource
  attributes, sampler, batch settings). Spans queue per worker and are sent every 5 s or 512
  at a time; a request never waits for the collector, and spans past the queue or in a batch
  the collector refuses are dropped, counted with `.metrics(&registry)` and logged with the
  new code `GIONG-E1219` at most once a minute. A setting that cannot work is
  `GIONG-E1221`. Off by default. Cost in the `bench/instr` web case: 10,946 instructions
  per unsampled request and 15,514 per sampled one, against 9,822 with a middleware that
  does nothing.

## [1.6.16] - 2026-12-09

Services that move off Tokio no longer need `tokio::sync`, a metrics crate, a multipart
parser, a JWT crate or a Redis Cluster client, and a stuck or overloaded worker now says
so. New, all off by default or opt-in: `sync::Mutex`, `RwLock`, `Semaphore`, `Notify`,
`watch` and `broadcast` (1.2 to 2.5 times `tokio::sync` within a worker; across two
threads `Mutex` is 0.96x and `Notify` 0.95x), `giong::metrics` with a giong-web `/metrics`
route (about 430 instructions per request), `Req::multipart` (4,059 MB/s, 2.36 times
multer), `middleware::RateLimit` (1,319 instructions and one allocation per counted
request) and `middleware::Jwt` (1.4 to 1.7 times jsonwebtoken with HMAC and 1.24 to 1.35
with `ES384`, 0% to 17% slower with Ed25519, P-256 and RSA), PostgreSQL arrays, streamed
results and multi-host failover, Redis Cluster and Sentinel (a pool on the new primary
under a millisecond after a failover instead of 10 s on the old one), `Builder::hang_guard`,
`Server::max_queue_delay`, and `Builder::short_polls_first`, which cuts short requests' p50
from 6.1 to 0.80 ms beside CPU-heavy ones for 7 to 11% of the heavy requests' rate. No
default changes.

### Added

- **giong**: `Builder::hang_guard(Duration)`, off by default: a thread of the runtime's own
  reports a worker that stays awake without moving on for the given time (a task that
  blocks its thread or computes without awaiting), on stderr as one JSON line with the task
  that holds it, the CPU time its thread used, the system call it waits in (Linux) and the
  fix (`GIONG-E0027`), and again when it moves on. `Handle::hangs()` returns the last 32
  as `observe::Hang`. Workers do no extra work for it: it reads the counters `Handle::pulse`
  reads.
- **giong-mcp**: `overview` lists the hangs the runtime's hang guard reported, so an agent
  sees stalls that ended before it looked.
- **giong**: `giong::metrics`, metrics in the OpenMetrics 1.0 text format with no new
  dependency. A `Registry` holds the program's own counters, gauges and histograms (one set
  of cells per CPU, so workers never write to the same cache line) and, with
  `Registry::with_runtime`, each worker's counters (`giong_worker_*`, read from
  `Handle::pulse`, so a stuck worker still reports) and, on Linux, the `process_*` families
  Prometheus' client libraries export. `Registry::encode` writes OpenMetrics text;
  `encode_as(Format::Prometheus)` the older text format. A bad name, labels or buckets panic
  with the new code `GIONG-E0300`. Opt-in: nothing runs until a program makes a registry.
- **giong-web**: `middleware::Metrics`, OpenTelemetry's stable HTTP server metric
  `http_server_request_duration_seconds` (by method, route pattern and status) counted into
  a registry, and `metrics::route`, a `/metrics` handler that answers OpenMetrics or the older
  text format as the scraper asks. The middleware adds about 430 instructions to a request
  (`bench/instr` web case: 10,249 with it, 9,822 with a middleware that does nothing).
- **giong-http**: `Server::max_queue_delay(Duration)`, off by default: each worker measures
  how long work waits for it (how late a short timer runs, or how long the worker has gone
  without running out of work, which also covers requests the kernel still holds), and when
  that wait stays above the given delay for 100 ms it admits only part of the new requests
  until it keeps up again (CoDel's target and interval, Breakwater's additive increase and
  multiplicative decrease). Refused requests get `503` with `Retry-After: 1` over HTTP/1.1,
  `REFUSED_STREAM` over HTTP/2 and `H3_REQUEST_REJECTED` over HTTP/3, all safe to retry
  (`GIONG-E1135`); new connections are refused in the same share, TLS ones before their
  handshake. giong-mcp's `sources` shows each worker's wait, the share it admits and its
  refusals.
- **giong-postgres**: one-dimensional arrays. `&[T]`, `Vec<T>` and `[T; N]` are array
  parameters of whatever `T` converts to, so a list goes into a statement as
  `WHERE id = ANY($1)` with `&ids`; they travel in binary, or as an array literal when
  the elements are text the server parses (`&str` for a `uuid[]`). An array column reads
  as `Vec<T>` (`Vec<Option<T>>` when elements may be `NULL`), taken apart from the text
  form array columns have always arrived in, so no column changes format. Arrays of
  enums and other types this crate does not know read as `Vec<String>` and go in as
  literals. Arrays of more than one dimension, and a list passed to `IN ($1)`, fail with
  an error that says what to do instead. The built-in `FromSql` implementations read
  their type's text too, which is how an array's elements reach them, and `Type::name`
  names the built-in array types (`integer[]`). New fuzz target `array`.
- **giong-postgres**: several hosts with failover. A URL may list hosts as libpq does
  (`postgres://app@db-a:5432,db-b:5432/shop`, or `host=a,b&port=5432,5433`), and
  `Config::fallback_host(host, port)` adds one in code; each connection tries them in
  order, each within the connect timeout. `target_session_attrs` (URL) and
  `Config::target_session_attrs` with the new `TargetSessionAttrs` (`Any`, `ReadWrite`,
  `ReadOnly`, `Primary`, `Standby`, `PreferStandby`) choose which kind of server a
  connection must reach, read from what PostgreSQL 14 and later report when a connection
  opens, or asked with one query of an older server. When no host fits, the error names
  every host and why it was passed over; cancel requests go to the host reached. A URL
  with several hosts was refused before; one host connects as it always did.
- **giong-postgres**: `Client::query_stream` and `Transaction::query_stream`, with the new
  `stream` feature (off by default): a statement's rows one at a time as they arrive, as a
  `RowStream` (`next`, `columns`, `rows_affected`), instead of all of them at the end. The
  client keeps at most about 256 KiB of rows not yet taken and stops reading until they
  are, so a result of any size streams in bounded memory and a slow consumer holds the
  server back; `max_result_size` limits each row of a stream. Errors while the statement
  runs come after the rows before them, and a stream dropped early leaves the connection
  usable. The `session` fuzz target streams too.
- **giong-redis**: Redis Cluster, with the new `cluster` feature (off by default). `Cluster::connect(&[seed, ..])` reads the slot map and the server's command table from one seed; `query`, `pipeline` and the command methods send each command to the primary that serves its keys (found from the key specifications of Redis 7 and Valkey, or `COMMAND GETKEYS` on Redis 6), over one connection per primary shared by every task of the worker; a pipeline that spans nodes is sent to all of them at once and its replies come back in order. `MOVED`, `ASK`, `TRYAGAIN` and `CLUSTERDOWN` are followed by themselves, up to five times, and the slot map is read again after resharding and failovers. `query_all` sends a command to every primary, `client_for(key)` opens a connection of its own for `WATCH` and blocking commands. New error kinds `ErrorKind::CrossSlot` (`GIONG-E3212`: keys in different slots, refused before sending) and `ErrorKind::Cluster` (`GIONG-E3213`: no node could serve the command, transient), and a `cluster` fuzz target.
- **giong-redis**: Redis Sentinel, with the new `sentinel` feature (off by default). `Config::sentinels(master, &[addr, ..])` and `Config::sentinel_password(..)`, or a `redis+sentinel://` / `rediss+sentinel://` URL (`?sentinel-password=`), make `Client::connect`, `Pool` and `PubSub::connect` ask the sentinels where the primary is before each connection, and check with `ROLE` that the server named is the primary (during a failover it asks again, until the connect timeout). A `Pool` also listens to one sentinel at a time for `+switch-master`, and leaves its connections to the old primary as soon as a failover is announced: in the tests it was on the new primary under a millisecond after the sentinels named it, instead of writing to the old primary for 10 s until the sentinels turned it into a replica. No new error code: no primary found is `GIONG-E3202` with what each sentinel answered, every sentinel refusing the password `GIONG-E3203`, an address that cannot be read `GIONG-E3201`.
- **giong**: `Builder::short_polls_first(bool)`, off by default: a worker polls the
  tasks whose recent polls were short before those that take 50 us or more of CPU,
  and between long polls takes in and answers the short requests that arrived
  meanwhile (least attained service per turn; no task starves). One server core with
  short and CPU-heavy requests at once: short requests' p50 6.1 ms -> 0.80 ms on
  x86-64 and 2.7 -> 0.38 ms on arm64, 6 to 8 times as many answered; the heavy
  requests lose 7 to 11% of their rate. Off, nothing changes
  ([bench/results/short-first](../bench/results/short-first/README.md)).
- **giong**: `sync::Mutex`, `sync::RwLock`, `sync::Semaphore` and `sync::Notify`, and the
  `sync::watch` and `sync::broadcast` channels: the waiting primitives that Tokio services
  reach for, now without pulling in `tokio::sync`. They serve tasks of every worker and plain
  threads, queue waiters in order inside their own futures (waiting allocates nothing), and
  take or give back a lock or permit with nobody waiting in one atomic compare-and-swap,
  where Tokio's `Semaphore` and `MutexGuard` take a lock on every release. Every wait is
  cancel safe, and each cross-thread handshake has a loom model. Two differences from Tokio
  on purpose: `watch` hands out `Arc<T>` snapshots, so a receiver never holds up a sender on
  another worker, and `watch::Sender::send` always stores the value, even with no receiver.
  Measured against `tokio::sync` (`bench/sync.sh`): 1.2 to 2.5 times within one worker;
  across two threads `Mutex` is 0.96x and `Notify` 0.95x, within noise, both bound by
  kernel wake-ups rather than the primitive.
- **giong**: `time::interval` and `time::interval_at` with `Interval::tick` and
  `MissedTickBehavior`. Missed ticks are skipped by default (Tokio fires them all at once),
  so a periodic job runs once after a stalled worker, not once per period it missed.
- **giong-web**: feature `jwt`: `middleware::Jwt` checks the bearer token (a JSON Web
  Token, RFC 7519) of every request and answers `401` with `GIONG-E1217` and
  `WWW-Authenticate: Bearer` when it is missing or not valid; handlers read the verified
  claims with `Req::claims::<T>()` and `Req::subject()`. `jwt::JwtKeys` takes the issuer's
  keys as PEM (Ed25519, P-256, P-384, RSA of 2,048 bits or more), as a JWK Set, or as HMAC
  secrets of 32 bytes or more; keys that cannot be used are refused when added
  (`GIONG-E1220`). The key decides the algorithm, never the token, so `alg: none` and HMAC
  signed with a public key are refused. Tokens must carry an unexpired `exp` and match
  `issuer` and `audience` when set (a token with an `aud` is refused by a service with
  none set, as RFC 7519 asks); `nbf` and `iat` are checked with 60 s of leeway; tokens over
  8 KiB, with `crit` extensions or encrypted (JWE) are refused. `optional()` lets requests
  without a token through. Signatures are checked with ring, already in the tree for
  giong-tls, and `ES384` with giong-tls's own P-384.
  Against jsonwebtoken 12 (aws-lc-rs) on the same tokens: 1.4 to 1.7 times as fast with
  HMAC, 1.24 to 1.35 times as fast with `ES384` (checked with giong-tls's own P-384), and
  0% to 17% slower with Ed25519, P-256 and RSA (ring), measured in `bench/results/web-jwt`.
- **giong-web**: `Req::multipart` and `Req::multipart_with` read a `multipart/form-data`
  body (RFC 7578: file uploads, forms) one part at a time, and each part's data as it
  arrives: on a route of a router with `stream_bodies` the upload comes off the connection as
  the handler asks for it, so a large file is never held in memory whole. `Field` gives the
  name, the file name (only its last component, so it cannot name another directory), the
  content type and any header, and the data by `chunk`, `bytes` or `text`. Every size is
  bounded (`MultipartLimits`: 1,000 parts, 1 MiB per field, 8 KiB of headers per part by
  default; files by the route's body limit). New codes `GIONG-E1214` (malformed form, `400`)
  and `GIONG-E1215` (over a limit, `413`). A new fuzz target, `multipart`, checks that reading
  a body whole and in pieces gives the same parts.
  It parses a 100 MiB upload at 4,059 MB/s, 2.36 times multer's 1,720 MB/s (the parser axum
  uses), measured in `bench/results/web-multipart`.
- **giong-web**: `middleware::RateLimit` answers `429 Too Many Requests` (`GIONG-E1216`,
  with `Retry-After`) to a client past its limit. `RateLimit::per_ip(name, requests, per)`
  counts by the client's address (an IPv6 address by its /64); `RateLimit::per_key` counts
  by anything the request carries, such as an API key. It is a generic cell rate algorithm:
  one 64-bit time per key, no timer, bursts of `requests` by default (`.burst(n)`). One
  table per name serves the whole process, so every worker and router counts a client
  once. Every counted response carries the `RateLimit` field of the IETF draft
  (draft-ietf-httpapi-ratelimit-headers-12), and a `429` also `RateLimit-Policy`. The table
  holds at most 100,000 keys (`.max_keys(n)`); when it is full and no bucket has emptied, a
  new key passes uncounted, so a flood of addresses cannot lock real clients out, and
  `GIONG-E1218` says so on standard error once a minute. Cost on a request it counts:
  1,319 instructions and one allocation more than an empty middleware (measured with
  `scripts/instr.py`, web case).

## [1.6.15] - 2026-12-08

A worker with many tasks no longer falls behind Tokio, and two opt-in latency options for
busy servers on Arm. A worker woken in random order across 1,000,000 tasks takes 192 ns per
wake-up and poll on x86-64 instead of 349 (Tokio 344), and 336 instead of 609 on a Neoverse
N2 (Tokio 547): the executor and both Linux drivers start loading the tasks and completions
they handle next, so the cache misses overlap. Below 256 tasks (2,048 on aarch64) nothing
changes. `Builder::spin_when_busy` lets a busy worker watch for its next burst instead of
sleeping between bursts microseconds apart (2.70M against 2.60M pipelined req/s on two
N2 cores, Tokio 2.69M, at more CPU), and `Builder::max_send_delay` hands the responses of
CPU-heavy turns to the kernel sooner (p99 8.72 ms against 10.16, Tokio 8.83, at 0.5-2.7%
fewer req/s on such handlers). Both are off by default; no default changes.

### Added

- **giong**: `Builder::spin_when_busy(duration)`, off by default: a worker busy-polls for up
  to `duration` before a sleep, but only when it slept less than `duration` between its last
  two bursts of work. Waking a sleeping worker costs the CPU that wakes it (inside a virtual machine, an
  exit to the hypervisor); a busy worker that sleeps between bursts microseconds apart
  watches for the next one instead, while an idle worker still sleeps at once. With 50 µs,
  two server cores and 100 pipelined connections on a 4-vCPU Arm Neoverse-N2 runner: 2.70M
  req/s against 2.60M without it (Tokio 2.69M), the server at 189% CPU against 140%. On an
  Intel Xeon 6975P runner it gains 4.6% with one core and nothing with two. Raw data in
  `bench/results/latency-options`.
- **giong**: `Builder::max_send_delay(duration)`, off by default: with io_uring, while a
  worker runs tasks that each take 50 µs or more of CPU, what they queued (their responses)
  goes to the kernel once `duration` has passed since it last did, instead of at the end of
  the worker's turn. On the same N2 runner with 250 µs, 50 connections on
  `/compute?n=25`: p99 8.72 ms against 10.16 ms without it (Tokio 8.83); on two cores every
  round stays under 10.3 ms, where without it p99 lands near 9 or 13 ms by round. It costs
  0.5-2.7% of requests per second on such handlers. Raw data in
  `bench/results/latency-options`.

### Changed

- **giong**: a worker with many live tasks or connections hides the cache misses of the
  ones it handles next: the executor starts loading the table slot, waker state and future
  of the tasks a few places ahead in its run queue, and the io_uring and epoll drivers the
  slots of a batch's completions or events, so that the misses overlap instead of coming
  one at a time. One worker woken in random order, on GitHub's runners: 1,000,000 tasks
  349 -> 192 ns per wake-up and poll on x86-64 (Tokio 344) and 609 -> 336 ns on a
  Neoverse N2 (Tokio 547);
  128,000 tasks 222 -> 91 and 378 -> 148 (Tokio 179 and 326): Gióng was slower than Tokio
  from about 100,000 tasks and is now faster there. An echo server with 16,000 connections
  uses 26% (x86-64) and 12% (arm64) less user CPU per request. Workers with fewer than 256
  tasks (2,048 on aarch64, where prefetching smaller tables cost 5 to 7%) run exactly as
  before, with no instruction more in any `bench/instr` case. No API change
  ([bench/results/prefetch](../bench/results/prefetch/README.md)).

## [1.6.14] - 2026-12-08

Faster task spawns and chains, and a faster giong-flate decoder on x86-64. Spawning and
joining a task takes 38 ns instead of 55 on a 4-vCPU VM (Monoio 44), a chain of tasks
answering each other through `sync::oneshot` 63 ns per task instead of 89 (Monoio 72),
and a oneshot 103 ns instead of 125 (Monoio 156); instructions per spawn drop from 1,020
to 912. giong-flate's decoder picks a BMI2 copy of its fast loop at run time on Haswell,
Zen and later: 0.94 to 0.96 times libdeflate 1.27's speed over Silesia, from 0.91 to
0.92, and 1% to 9% less time on gzip bodies of 1 KiB to 1 MiB. Still slower than
libdeflate: the decoder by 4% to 6%. No API is added, removed or changed, and no default
changes.

### Changed

- **giong**: spawning and joining a task is cheaper, and a chain of tasks answering each
  other through `sync::oneshot` is faster than on Monoio. A spawn writes its task into the
  task table once, in place (it was built on the stack and copied, with loads wider than
  the stores that wrote it, which stalled every spawn), the result slot is a plain cell
  instead of two `RefCell`s (16 bytes less per task, so per idle connection), a
  `JoinHandle` finds that slot without a virtual call, and a finished task's last drop
  does no work. `sync::oneshot` takes its shared block from the worker's cache of task
  blocks instead of the allocator. `bench/core.sh` on a 4-vCPU VM: `spawn` 55 to 38 ns
  (Monoio 44), `chain` 89 to 63 ns per task (Monoio 72), `oneshot` 125 to 103 ns (Monoio
  156). Instructions per spawn 1,020 to 912 (`scripts/instr.py`). No API change.
- **giong-flate** decompresses 3% to 4% faster on x86-64 processors with BMI2 (Haswell and
  later, Zen): the decoder's fast loop has a second copy compiled with BMI2, chosen at run
  time as libdeflate chooses its own. Over the Silesia corpus that is 0.94 to 0.96 times
  libdeflate 1.27's speed, from 0.91 to 0.92, and 0.90 to 1.00 times per file on
  libdeflate's stream; gzip bodies of 1 KiB to 1 MiB take 1% to 9% less time. Both copies
  are the same safe Rust; the call into the BMI2 copy is giong-flate's one `unsafe`
  outside the checksums. No API change
  ([bench/results/flate](../bench/results/flate/README.md)).

## [1.6.13] - 2026-12-07

A WebSocket broadcast that holds under overload, and the last crypto gaps to aws-lc-rs
closed. A giong-http server that broadcasts small frames no longer falls behind for good
when it is pushed past what one core can write: in a 1,000-user chat room on one core,
12,000 messages/s offered now delivers 11.9M messages/s at 16 MB, where it delivered 0.57M
at 1.5 GB, against Bun's 8.3M at 79 MB; and a broadcast frame goes out in the same turn of
the event loop, so the median delivery at 1,000 messages/s takes 2.9-3.5 ms instead of
4.7-6.2 (Bun 2.9). X25519 is now level with aws-lc-rs (client 26.9 µs against 27.2,
server 26.7 against 27.0), a TLS client's P-384 ECDH takes 151 µs (aws-lc-rs 166), and an
ML-DSA key pair 19.3, 32.5 and 48.9 µs for ML-DSA-44, -65 and -87 (aws-lc-rs 24.4, 42.4
and 66.9). Still slower than aws-lc-rs: the P-384 shared secret alone (124.7 µs against
120.3) and ML-DSA-87 key generation without AVX-512 (3%). giong-flate decompresses at 0.92
times libdeflate 1.27's speed over Silesia, up from 0.77-0.80, and gzip bodies of 8 KiB to
1 MiB take up to 33% less time; still in safe Rust.

Behaviour change to check before upgrading: giong-http's WebSocket writes a broadcast
frame in the turn that queued it, and `max_queued_bytes` now bounds the memory a send
queue really holds. No API is added, removed or changed.

### Changed

- **giong-flate** decompresses at 0.92 times the speed of libdeflate 1.27 over the Silesia
  corpus (one stream, level 6), against 0.77 to 0.80 before: 1.15 to 1.19 times as fast,
  measured against libdeflate in the same run, and 0.86 to 0.99 times libdeflate's speed
  per file on its own stream. The decoder takes libdeflate
  1.27's table layout: one entry holds two literals, or a literal and a short length, when
  their codes fit in its 12 bits together; a block gets those entries only when it has
  room to gain from them. gzip bodies of 8 KiB to 1 MiB take up to 33% less time, and 1
  KiB bodies the same or less. Safe Rust, no API change
  ([bench/results/flate](../bench/results/flate/README.md)).
- **giong-tls**, **giong-quic**: X25519, P-384 and ML-DSA key generation are faster, and
  close most of what was left between them and aws-lc-rs. Every inversion of X25519 and
  P-384 runs Bernstein and Yang's division steps on one packed 64-bit word per block of
  twenty, as s2n-bignum does (`cmov` assembly on x86-64, the same in Rust elsewhere): an
  X25519 inversion takes 1.29 µs instead of 1.67. P-384's point doubling computes its three
  linear combinations with one `mulx` block each and no longer waits on one of them. ML-DSA
  draws its secret vectors sixteen half-bytes at a time with AVX2. On a 4-vCPU Xeon: a
  client's side of X25519 takes 26.9 µs (was 28.7), level with aws-lc-rs' 27.2, and a
  server's 26.7 µs (was 27.1; aws-lc-rs 27.0); P-384 ECDH as a TLS client does it takes 151
  µs (was 164; aws-lc-rs 166), the SecP384r1MLKEM1024 client side 177 µs (was 186;
  aws-lc-rs 203) and server side 167 µs (was 175; 184), a P-384 signature 33.4 µs (was
  34.6; 68.0). An ML-DSA key pair takes 19.3, 32.5 and 48.9 µs for ML-DSA-44, -65 and -87
  (was 23.7, 40.1 and 59.0; aws-lc-rs 24.4, 42.4 and 66.9), and 24.8, 40.1 and 68.9 µs on a
  processor with AVX2 but not AVX-512 (was 28.9, 49.2 and 72.1). Still slower than
  aws-lc-rs: the P-384 shared secret alone (124.7 µs against 120.3) and ML-DSA-87 key
  generation without AVX-512 (3%). Every path stays constant time (`scripts/ct.sh`). Raw
  data in `bench/results/crypto-gaps`.
- **giong-http**: a frame queued by a WebSocket broadcast is written in the same turn of the
  event loop, together with every frame the turn's other tasks queue for that connection, not
  one turn later: the median time from a chat message to its delivery to 1,000 users at 1,000
  messages/s goes from 4.7-6.2 ms to 2.9-3.5 ms (Bun: 2.9 ms).

### Fixed

- **giong-http**: a WebSocket server that broadcasts small frames with `WebSocket::queue` no
  longer collapses when it is pushed past what one core can write. Each frame was queued on
  every connection as a piece of its own, and each write of 64 pieces moved all the others, so
  the further behind a connection was, the slower it was written: in a 1,000-user chat room on
  one core, 12,000 messages/s offered delivered 0.57M messages/s at 1.5 GB RSS. Small frames
  are now copied onto a few buffers per connection that each write takes whole, and
  `max_queued_bytes` bounds the memory a queue really holds: the same load delivers 11.9M
  messages/s at 16 MB, against Bun's 8.3M (69% of what was offered) at 79 MB
  ([#793](https://github.com/giong-run/Giong/issues/793)).

## [1.6.12] - 2026-12-07

P-384 faster than aws-lc-rs, and a second post-quantum hybrid. giong-tls' own P-384 now
signs in 34.5 µs (aws-lc-rs 68.5), makes a key pair in 29.7 µs (42.3) and verifies in
136 µs (165); a server's own work on a full handshake with a P-384 key and secp384r1 takes
191 µs (212), a client's on a P-384 chain 609 µs (744). The shared secret alone is still
6% slower than aws-lc-rs (126 µs against 119), so a client's secp384r1 exchange is 3%
slower (164 µs against 160). New: the hybrid key exchange SecP384r1MLKEM1024 (codepoint
0x11ED, P-384 with ML-KEM-1024, the parameters CNSA 2.0 names) on giong-tls' own code:
client side 184 µs against 198 for the same group built from aws-lc-rs' parts, server side
168 µs against 175, ML-KEM-1024 alone 34 µs against 48. It is checked against every
ML-KEM-1024 case of NIST's ACVP server, against libcrux by fuzzing, by handshakes both ways
with aws-lc-rs, and for constant time on x86-64 and arm64.

Behaviour change to check before upgrading: SecP384r1MLKEM1024 is offered by default,
after X25519MLKEM768. A client still sends only X25519MLKEM768's key share and names the
larger group in its list; a server takes SecP384r1MLKEM1024 from a client that sends it.
`GIONG_TLS_KX=classical` turns both hybrids off. No API is added, removed or changed.

### Added

- **giong-tls**, **giong-quic**: the post-quantum hybrid key exchange SecP384r1MLKEM1024
  (draft-ietf-tls-ecdhe-mlkem, codepoint 0x11ED: P-384 ECDH with ML-KEM-1024, the
  parameters NSA's CNSA 2.0 names), on giong-tls' own P-384 and a new ML-KEM-1024 that is
  the same code as its ML-KEM-768 at rank 4. TLS 1.3 only. Offered after X25519MLKEM768,
  so a client still sends X25519MLKEM768's key share first and names the larger group in
  its list only; a server takes SecP384r1MLKEM1024 from a client that sends it, in one
  round trip. `GIONG_TLS_KX=post-quantum-only` keeps both hybrids, `classical` neither.
  Client side 184 µs against 198 µs for the same group put together from aws-lc-rs' parts,
  server side 168 µs against 175 µs; ML-KEM-1024 alone 34 µs against 48 µs. Checked
  against every ML-KEM-1024 case of NIST's ACVP server, against libcrux's formally verified
  ML-KEM-1024 by the fuzz target `mlkem_reference`, and by handshakes both ways with the
  aws-lc-rs referee; `scripts/ct.sh` checks ML-KEM-1024 for constant time.

### Changed

- **giong-tls**, **giong-quic**: P-384 is faster than aws-lc-rs where TLS uses it. The
  field product and square are each one `mulx`/`adcx`/`adox` block (BMI2 and ADX), every
  inversion uses Bernstein and Yang's division steps (constant time for secrets), a fixed
  base point is added from affine tables, and a server makes its key pair and the shared
  secret with one inversion. A signature takes 34.5 µs (aws-lc-rs: 68.5 µs), a key pair
  29.7 µs (42.3 µs), a verification 136 µs (165 µs); a server's own work on a full
  handshake with a P-384 key and secp384r1 191 µs (212 µs), a client's on a P-384 chain
  609 µs (744 µs). The shared secret alone is still 6% slower (126 µs against 119 µs), so a
  client's secp384r1 exchange is 3% slower (164 µs against 160 µs). Raw data in
  `bench/results/p384` and `bench/results/p384-secret`.

## [1.6.11] - 2026-12-07

Gióng's own P-384, faster compression, and memory given back after load. ECDSA on P-384
(certificates, CertificateVerify, server keys) and the secp384r1 key exchange now run on
giong-tls' own code instead of *ring*'s: a verification takes 176 µs against 481, a
client's full handshake with a P-384 chain 794 µs against 2,030, a signature 83 µs
against 269 and an ECDH 258 µs against 496 (aws-lc-rs is still ahead: 163, 728, 65 and
156), with signing and ECDH checked for constant time on x86-64 and arm64. Making an
ML-DSA key from a seed is 10% to 18% faster, ahead of aws-lc-rs with AVX-512 and still
11% to 13% behind it with AVX2 alone. giong-flate compresses 1.2 to 2.4 times as fast at
levels 3-9 with slightly smaller output (level 6: 88.6 MB/s against 36.9), though a
1 KiB body takes 9.0 µs instead of 7.8. `sync::oneshot` takes no lock: a request answered
over one takes 118 ns instead of 191 (Monoio 149). A worker returns a burst's memory after
a quiet second: an HTTP server holds 3.33 MB 1.5 s after its load instead of 4.17
(Tokio 3.79). Behind the new `unstable-local-sync` feature, off by default,
`giong::sync::local` has channels between tasks of one thread at 7.0 ns a value (Monoio
11.3). Fixed: readers that stop reading made an io_uring worker copy up to three buffer
pools to the heap; it is now about one (7.6 MiB instead of 23-29).

Behaviour change to check before upgrading: P-384 keys, signatures and secp384r1 use
giong-tls' own code by default; `GIONG_TLS_SIG=classical` and `GIONG_TLS_KX=classical` go
back to *ring*'s. One API is added behind a feature; none is removed or changed.

### Added

- **giong**: `giong::sync::local`, channels between tasks of one worker thread, behind the
  new `unstable-local-sync` feature (off by default; not part of the 1.0 API until
  stabilised). `local::unbounded()` and `local::bounded(n)` have the API of
  `sync::mpsc::unbounded` and `mpsc::bounded` (the same error types, waiting senders served
  in arrival order, cancel-safe sends and receives, the per-task budget), but their halves
  are not `Send`, so a send and a receive take no lock and no atomic operation.
  `bench/core.sh 5` on io_uring, ns per value: one producer 7.0 (`mpsc` 17.8, Monoio 11.3,
  Glommio 20.2), four producers into 128 slots 11.1 (`mpsc::bounded` 30.7, Monoio 19.3,
  Glommio 36.2), two tasks bouncing a value 88.3 (`mpsc` 157, Monoio 128, Glommio 138)
  ([bench/results/core/local-2026-12-06](../bench/results/core/local-2026-12-06/README.md)).
- **giong-tls**, **giong-quic**: ECDSA signatures on P-384 (SHA-384 and SHA-256, in
  certificates and in CertificateVerify) are verified by giong-tls' own code instead of
  *ring*'s, which is three times slower for that curve: 176 µs per verification against
  481 µs (aws-lc-rs: 163 µs), and a client's full handshake with a P-384 chain takes
  794 µs instead of 2,030 µs (aws-lc-rs: 728 µs). P-384 is where PKIs are moving as
  Chrome and Edge stop trusting P-256 authority keys on 2027-03-15. Checked against every
  P-384 case of Project Wycheproof, against *ring*, and by the new fuzz target
  `p384_reference`; `GIONG_TLS_SIG=classical` goes back to *ring*'s code.
- **giong-tls**, **giong-quic**: P-384 private keys (PKCS#8 or SEC 1, through
  `Certificates::from_pem`, `from_pem_isolated` and `TlsConnector::client_auth` as before)
  sign with giong-tls' own constant-time ECDSA, and the secp384r1 key exchange is
  giong-tls' own: a signature takes 83 µs instead of 269 µs on *ring* (aws-lc-rs: 65 µs),
  an ECDH 258 µs instead of 496 µs (aws-lc-rs: 156 µs), and a server's own work on a
  full handshake with a P-384 key and secp384r1 290 µs instead of 527 µs (aws-lc-rs:
  203 µs). The nonce is hedged (the key, the hash and 32 random bytes); `scripts/ct.sh`
  checks key generation, ECDH and signing for constant time; *ring* verifies the
  signatures and interoperates on secp384r1 in TLS 1.3 and 1.2; the new fuzz target
  `p384_private_key` compares the key reader with *ring*'s. `GIONG_TLS_SIG=classical`
  leaves P-384 keys to *ring*, `GIONG_TLS_KX=classical` leaves secp384r1 to it.

### Changed

- **giong**: `sync::oneshot` no longer takes a lock: its state is one atomic word, so a
  value sent and received costs four or five atomic operations instead of about sixteen. A
  request answered over a oneshot by a new task takes 38% less time (`bench/core.sh`
  `oneshot`, 191 to 118 ns on io_uring, 195 to 125 on epoll), ahead of Monoio (149) and
  Glommio (157), and a chain of tasks passing a token along oneshots 44% less (`chain`, 152
  to 84 ns per task; Monoio 65). `bench/instr` `oneshot`: 278 to 148 instructions. No API
  change ([bench/results/core/vm-2026-12-06](../bench/results/core/vm-2026-12-06/README.md)).
- **giong**: a task whose waker no other thread holds (every first poll, and every poll
  after `yield_now`) starts its poll with a plain store instead of an atomic swap:
  `yield_now` 22% faster (17.9 to 14.0 ns), `spawn` 5% (55.0 to 52.1 ns).
- **giong-flate** compresses 1.2 to 2.4 times as fast at levels 3-9 over the Silesia
  corpus (level 6: 88.6 MB/s against 36.9 before), with 0.8% to 1.9% smaller output, and
  writes 4% less at level 2 (at 0.98 times the speed). Levels 2-9 now use libdeflate's
  match finder (16-bit positions, 3-byte and 4-byte hash heads, chains of 16-bit links)
  and its block heuristics (blocks end where the data changes, and the shortest match
  worth taking follows from how many distinct bytes a block holds), in safe Rust. At
  levels 6, 8 and 9, which use libdeflate's settings, the output is within 0.06% of
  libdeflate's size at 0.79 to 0.90 times its speed. Through a reused compressor
  (`Deflate::reset`), an 8 KiB JSON body at level 6 takes 39 µs instead of 40 and a
  64 KiB one 381 instead of 510; a 1 KiB one takes 9.0 µs instead of 7.8
  (`bench/results/flate`, with every loss). No API changed.
- **giong-tls**, **giong-quic**: making an ML-DSA signing key from a seed (what loading a
  PKCS#8 key with a seed does) is 10% to 18% faster, and now faster than aws-lc-rs' key
  generation on processors with AVX-512: 22.6, 38.9 and 55.9 µs for ML-DSA-44, 65 and 87
  against 23.6, 42.0 and 62.8 µs (it was up to 17% slower). With AVX2 alone it is still
  11% to 13% slower. ŝ1 is kept instead of transformed twice, the expanded private key is
  no longer encoded for a key that does not keep it, and less memory is zeroed and wiped
  (`bench/results/mldsa-sign`). Still checked by `scripts/ct.sh`.
- **giong**: a worker gives the memory of a burst of tasks back once it has been quiet for a
  second. After 32 tasks have ended on it, it sleeps at most a second at a time, and at the
  end of a second in which it polled fewer than 64 tasks it empties its caches of free task
  blocks and wakers and asks glibc to return free pages (`malloc_trim`, still at most once a
  second per process); a busy second in which fewer than 32 tasks ended stops the look until
  32 more have. Before, this happened only when a burst grew the task table past 4,096 slots.
  The HTTP server of `bench/run.sh` holds 3.33 MB instead of 4.17 MB 1.5 s after its load on
  one core (Tokio: 3.79 MB), and 4.02 instead of 5.85 MB on two cores (Tokio: 4.71 MB).
  `bench/instr` counts move by +1 to +6 instructions per operation (spawn +0.6%, yield +0.3%,
  the others at most +0.08%). `bench/results/quiet-release/`.

### Fixed

- **giong**: under `giong dev` on io_uring, a worker whose thread was blocked (a handler
  calling `std::thread::sleep`) no longer keeps new connections from the other workers or,
  after a restart, from the next build. io_uring's accept waits on the shared listening
  socket as an exclusive waiter, so each new connection woke only the blocked worker, which
  could not take it: fresh connections timed out until the old build exited. Inherited
  listeners now wait for the socket to be readable and accept themselves. Only `giong dev`'s
  path changes; listeners a service binds itself are untouched.
- **giong**: readers that stop reading make an io_uring worker copy at most about one buffer
  pool's size to the heap again, instead of up to three or more. Since the fix for receives
  under heap pressure, a stream receive armed while the ring of whole buffers had none took
  buffers from the packed ring, which was still refilled, so each such receive could drain a
  whole pool's worth from the socket onto the heap. Past half the pool's size on the heap, the
  packed ring now gets no more buffers and the ones that come back go to the spare buffers:
  receives of readers that stopped run dry and stay unarmed until their readers read. With 128
  such readers and an 8 MiB pool, 7.6 MiB is copied instead of 23-29 MiB.

## [1.6.10] - 2026-12-06

Post-quantum TLS by default, and Gióng's own JSON and deflate. TLS 1.3 and QUIC now offer
X25519MLKEM768 first, on every link giong makes (HTTP server and client, HTTP/3, gRPC,
PostgreSQL, MySQL, Redis), with Gióng's own ML-KEM-768, SHA-3 and X25519: an ML-KEM-768
exchange takes 22.8 µs against aws-lc-rs' 35.8, a server's X25519 26.4 µs against *ring*'s
48.6, and a post-quantum handshake runs 13.6% fewer instructions than tokio-rustls on
aws-lc-rs for a full one. Certificates signed with ML-DSA-44/65/87 are verified (one ML-DSA-65
verification 27.2 µs against 39.9) and can be served, with Gióng's own constant-time signing;
a constant-time check runs on every change. `GIONG_TLS_KX=classical` keeps *ring*'s X25519
first, and the new `GIONG_TLS_KX=post-quantum-only` refuses any peer without the hybrid
(`GIONG-E2016`). giong-json and giong-flate are on crates.io: giong-mcp, giong-cli and
giong-web read JSON with giong-json, and the HTTP client, giong-grpc and giong-web compress
with giong-flate, so serde_json and miniz_oxide leave their dependencies. giong-flate
decompresses 1.57 times as fast (0.88 times libdeflate) and checks CRC-32 and Adler-32 with
vector instructions, so a gzipped 1 MiB body decompresses in 46% less time. WebSocket comes
to giong-http (feature `websocket`, every Autobahn case passing, server and client).
giong-postgres can gather answers on a shared connection (`Config::gather_answers`, off by
default: 196.5k statements a second on one connection against Bun's 146.8k). Behind
features that are off by default: live connections handed to the next process on deploy
(`unstable-handoff`: 0 failed requests in a rolling deploy at 4,000 requests/s),
`sandbox::seal` with effect manifests (`unstable-grants`), a PKU key vault for TLS records
and a separate key process for certificate keys. An idle HTTPS connection holds 36% less
memory, and an io_uring worker 12% less after load. Fixed: io_uring stream readers could
hang with the whole receive pool free; a stray `ECANCELED` about once in a million
operations; a UDP reply that never went out on macOS. The first key exchange of a process
takes about 0.35 ms more, to build the X25519 table.

Behaviour changes to check before upgrading: giong-redis refuses a password over `redis://`
to another machine (`GIONG-E3201`; `?tls=disable` or `Tls::Disable` allows it), and
giong-postgres refuses an MD5 password there (`require_auth=md5` allows it). giong-web's
`Req::json` answers `400` to a body that repeats a key or nests past 128 levels and `422` to
a struct sent as an array, refuses numbers too large for an `f64`, and `json()` answers `500`
for a NaN or infinite float; giong-mcp and giong-cli refuse repeated JSON keys too. Methods
are added; no API is removed or changed.

### Added

- **giong**: an effect manifest (`Builder::effects`, feature `unstable-grants`) whose
  connect rules are all addresses and ranges now keeps the rings' connects to them from
  start-up, by a classic BPF filter on io_uring's `connect` (Linux 7.2.11; the report's
  `Layer::ConnectFilters`). The filter compares whole masked words, so a field the
  kernel leaves zero fails closed. On an io_uring runtime, `sandbox::seal` then refuses
  `connect(2)`, so the rings are the only way to connect, and the self-proof tries a
  ring connect to an address the manifest does not list. Kernels from 7.2 to 7.2.10
  (CVE-2026-99042) and older ones get no filter. Landlock's port rules still apply
  there, and `Sandbox::require` does not fail for the missing filter.
- **giong**: `Grant::parse` (feature `unstable-grants`) reads an effect manifest from text,
  one rule per line in the words `Grant::rules` prints (`files /srv/data read-write`,
  `listen 0.0.0.0:8080`, `connect db.internal:5432`).
- **giong**: learning mode for the effect manifest. With `GIONG_EFFECTS_LEARN=<file>`, a
  runtime given `Builder::effects` refuses nothing (its sandbox runs in audit mode), and
  each effect giong checks is added to the file as a manifest line when the runtime ends:
  directories read or changed, ports listened on, hosts and addresses connected to,
  programs run. A connect to an address a name resolved to is the name's line.
- **giong**: a runtime whose manifest let the start-up layers allow more file access than the
  sandbox's `FileAccess`, and that ends without `sandbox::seal`, says on stderr that only
  giong's own lexical check of paths kept that access to the manifest's directories.
- **giong-cli**: `giong sandbox check <manifest> <learned>` fails (`GIONG-E5026`) for each
  effect of a learning run that no manifest rule allows, and lists unused rules
  (`GIONG-E5027`). A CI step catches code reaching for something the sealed service would
  be refused.
- **giong**: `Builder::effects(Grant)` (feature `unstable-grants`, off by default) gives the
  process an effect manifest. At `sandbox::seal`, the grant's directories become Landlock
  rules: read beneath a `ReadOnly` one, everything but execute beneath a `ReadWrite` one.
  Its listen and connect ports become Landlock TCP port rules, so the kernel refuses every
  other path and port, on io_uring's rings as well as by system call. The sandbox's
  `FileAccess` stays what is allowed elsewhere. Before the seal, giong checks its own
  operations by path against the manifest. The self-proof also tries a write to a file in
  each read-only directory, and a bind and a connect on a port the manifest does not list.
  Directories wider than the sandbox's `FileAccess` need Landlock ABI 8 (Linux 7.0):
  `Sandbox::require` fails without it, and `Sandbox::best_effort` keeps the sandbox's
  `FileAccess` for them.
- **giong-json** `serde` feature (off by default): `giong_json::serde::{from_str, from_slice,
  from_slice_with, to_string, to_string_pretty, to_vec, to_vec_pretty, write_to}` read any
  `Deserialize` type from JSON and write any `Serialize` type, with no serde_json, as strict
  as `parse` (new codes `GIONG-E4309` for JSON that does not fit the type, `GIONG-E4310` for
  a NaN or infinite float). Floats are printed by giong-json's own Schubfach/Żmij printer
  (byte for byte serde_json's text, checked on every `f32` and a billion `f64`s) and read
  correctly rounded by its own Eisel-Lemire reader. Against serde_json on the
  json-benchmark structs: reads 1.51x to 1.65x faster on canada and citm_catalog and ties
  on twitter (0.99x); writes 1.04x to 1.46x faster. Untyped writes got faster too (canada
  1.65x, was 1.27x). Raw data in `bench/results/json`.
- **giong-json** (new crate): JSON parsing, writing and a `json!` macro
  in safe Rust with no dependencies, to replace serde_json in giong-mcp and giong-cli. Strict
  RFC 8259 and I-JSON: repeated keys, lone surrogates and nesting past 128 levels (by
  default) are refused, with coded errors `GIONG-E4301` to `GIONG-E4308` that give the
  line, column and byte. Numbers that are not 64-bit integers keep the text they were read
  from. Against serde_json with `preserve_order`, it parses 1.41 to 1.89 times faster,
  writes 1.12 to 1.43 times faster and the parsed value holds 1.9 to 4.1 times less heap
  (canada, citm_catalog, twitter). Passes JSONTestSuite, checked against serde_json both
  ways and by a fuzz target; raw data and losses in `bench/results/json`.
- **giong-http**, **giong-tls**, **giong**: live connections handed to the next process of a
  service on deploy, so that keep-alive clients neither connect again nor repeat a TLS
  handshake. `Server::handoff_path(path)` binds a Unix socket at start and, at shutdown,
  hands the server's idle HTTP/1.1 connections, plain and TLS 1.3, to the process that bound
  it since (the socket by `SCM_RIGHTS` and about 100 bytes of TLS record state);
  `Server::handoff_allow_exe` names the executable a receiver may run when it is not the
  running one's; `giong_http::handoff_stats()` counts what moved. Behind the new
  `unstable-handoff` features (off by default, Linux only; nothing is compiled without it).
  New codes `GIONG-E0055` (receiver refused), `GIONG-E0056` (format not understood),
  `GIONG-E0057` (broke half way) and `GIONG-E0058` (state not usable). Measured on a rolling
  deploy with 1,000 keep-alive clients at 4,000 requests/s and a new process every 4 s: 0
  failed requests and 0 new connections, against 3,100-5,000 failed requests and 4,400-6,100
  new connections when only the listening socket is passed on; 102 bytes and 9-29 µs per TLS
  connection (`docs/design/connection-handoff.md`, `bench/results/handoff/`).
- **giong-tls**, **giong-quic**: certificates and TLS 1.3 handshakes signed with ML-DSA-44,
  ML-DSA-65 or ML-DSA-87 (FIPS 204, RFC 9881, the 0x0904-0x0906 schemes) are verified, on the
  client and on a server that asks for client certificates, with a verification of giong-tls'
  own on the SHA-3 of its key exchange (*ring* has none; no new dependency, Rust 1.80 still):
  a private PKI can issue post-quantum certificates today, for internal mTLS or a database on
  OpenSSL 3.5. A client offers the three schemes after the others, as rustls with aws-lc-rs
  does. Checked against all 135 pure ML-DSA sigVer cases of NIST's ACVP server, OpenSSL 3.5
  (a chain of the three sets, and handshakes both ways), rustls on aws-lc-rs, and libcrux's
  formally verified ML-DSA in the new fuzz target `mldsa_reference`.
  `GIONG_TLS_SIG=classical` turns it off. An ML-DSA-65 chain makes a server's first flight
  14,862 bytes instead of 1,364 with ECDSA P-256, and a client's side of a full handshake
  282 µs instead of 242; one ML-DSA-65 verification takes 54 µs, 37% more than aws-lc-rs'
  40 µs. `bench/results/mldsa`.
- **giong-tls**, **giong-quic**: a server or client can hold an ML-DSA-44, ML-DSA-65 or
  ML-DSA-87 certificate of its own. `Certificates::from_pem`,
  `Certificates::from_pem_isolated`, `TlsConnector::client_auth` and giong-quic's
  configurations take an ML-DSA private key in PKCS#8 (RFC 9881: the seed, the expanded
  key or both, as OpenSSL 3.5 writes them) and sign the handshake with it, with giong's
  own FIPS 204 signing (hedged), since *ring* has none. It passes every pure keyGen and
  sigGen case of NIST's ACVP server (345), matches libcrux's ML-DSA byte for byte under
  fuzzing, and its signatures are checked by aws-lc-rs in handshakes. One ML-DSA-65
  signature takes 110 µs against 124 µs for aws-lc-rs (10% to 26% faster over the three
  sets); key generation is up to 17% slower than aws-lc-rs', once per key
  (`bench/results/mldsa-sign`). `GIONG_TLS_SIG=classical` refuses ML-DSA private keys
  along with the verification. No new API.
- **giong-quic**: the native QUIC engine (`unstable-native-quic`, off by default, work in
  progress) gives each client two address validation tokens once its handshake is done
  (NEW_TOKEN, RFC 9000 section 8.1.3) and takes one back in the first packet of a later
  connection from the same IP address: that connection gets no Retry from a server under
  load, and the server's first flight is not held to three times what the client sent, which
  saves a round trip where the certificate chain is long (three flights of the client become
  two with a 4.5 kB certificate, in memory). A token is good for a day and taken once, by a
  log the server's workers share. The native engine is also tested with the ClientHello of two
  datagrams that the post-quantum key exchange makes: halves in either order, lost, repeated
  and after a Retry; it costs no round trip.
- **giong-durable** (unpublished): `file::FileJournal`, giong's own journal and the new
  default in the docs. One append-only log file per worker, written through giong's file
  I/O (io_uring on Linux) with no database and no blocking threads: the appends of one
  worker turn are one write and one `fdatasync`, records carry a CRC-32C, a batch torn by
  a crash is cut off on open while damage before the last batch refuses to open (it was
  acknowledged, so it is never cut), and the log is rewritten with its live records once most of
  it is dead. Against the SQLite journal, 5-step workflows run as fast at conc 1 (within
  noise), 1.19x at conc 8 and 1.50x at conc 64, with 7-39% less CPU
  (`bench/results/durable-journal`).
  Checked by cutting the log at every byte, flipping bits in every batch, and
  `kill -9` at random moments. The `sqlite` feature stays.
- **giong-tls**: the README says how a private PKI keeps an ML-DSA-65 server flight
  inside one TCP window: clients trust the intermediate (`TlsConnector::with_root_pem`)
  and the server sends its leaf alone, 9,312 bytes instead of 14,862, two signatures to
  check instead of three. Certificate compression (RFC 8879) saves 232 bytes of an
  ML-DSA-65 chain and does not; `bench/cert-compression.py` measures it.
- **giong-postgres**: `Config::gather_answers(true)`, off by default. While the server
  owes a connection two answers or more, its reader lets them gather for 20 µs before it
  reads again, so the server no longer wakes it once per statement (40% of the server's
  time on a shared connection). One connection shared by 64 tasks then runs 184.1k point
  statements a second against 52.1k off and tokio-postgres's 55.6k (p99 0.56 against
  1.61 ms), and 196.5k against Bun 1.4.4's 146.8k. The cost is the client's core, which
  polls instead of sleeping, and more client CPU per statement at 4 tasks; it backs off
  when gathering brings fewer than two answers, and 100-row reads and inserts stay within
  -10% and +7% of off. Off, nothing changes (+0.09% instructions per statement).
  Measurements in `bench/results/postgres-gather/`.
- **giong-json** and **giong-flate** are published on crates.io, from 1.6.9, and released
  with the other crates from now on.
- **giong-quic**: an endpoint for the QUIC interop runner (`giong-http/examples/qns.rs`, image
  and script in `giong-quic/interop/`) and a `QUIC interop` workflow that runs it against
  quinn, quiche, ngtcp2 and msquic on both QUIC engines.
- **giong**: `giong::sandbox::seal()` seals a sandboxed process once start-up is done: a
  Landlock domain (ABI 8, every thread at once) and a seccomp filter (every thread at once)
  refuse running a program, reading another process, new io_uring rings, mounts, namespaces,
  modules, `bpf`, operations by path beyond the sandbox's `FileAccess` and sockets beyond its
  new `Network` setting (`Sandbox::network`, `Network::Connect` by default, `Network::None`
  for no new socket). Then a self-proof tries what is forbidden, by system call and on every
  worker's ring inline and on io_uring's kernel workers, and fails with `GIONG-E0600` if
  anything gets through. `Report::advisories` names kernel bugs that concern the sandbox
  (CVE-2026-80713 on Linux 7.0 to 7.1.7, closed by the seal). Off unless called.
- **giong-tls**: each worker counts the handshakes it completes by their key exchange.
  `giong::observe::snapshot()` lists a source of kind `tls` named `key exchange` with
  `post_quantum`, `classical` and `resumed_without` (TLS 1.2 sessions resumed), and
  giong-mcp's `sources` tool reports it: how many of a service's connections agreed on
  X25519MLKEM768 and how many could still be decrypted from a recording later. No new API.
- **giong-tls**: `Certificates::from_pem_isolated(cert, key_file)`, `add_pem_isolated` and
  `replace_pem_isolated` keep a certificate's private key out of the server. A separate
  key process reads the key file, makes itself non-dumpable, seals itself with a seccomp
  filter and only signs handshakes, so a bug that lets an attacker read the server's memory
  or run code in it cannot take the key away. Linux (x86_64, aarch64); off unless used.
  Only full handshakes sign: on a 4-vCPU VM a full handshake took 11-12 µs more with the
  key process on the server's core (+1.5% to +2.9%), 51-66 µs more when it is woken on an
  idle core, and a server on one core made 3.7% fewer full handshakes per second; resumed
  handshakes cost the same (`bench/key-process.sh`). New codes `GIONG-E2030` (the key
  process did not start) and `GIONG-E2031` (it stopped answering).
- **giong-tls**, **giong-quic**: `GIONG_TLS_KX=post-quantum-only` in the environment makes
  X25519MLKEM768 the only key exchange the configurations giong builds offer and accept. A
  peer without it, or one offering TLS 1.2 alone, is refused with the new code
  `GIONG-E2016` (`TlsNotPostQuantum`) instead of falling back to X25519, which NSA's
  advisory of December 2026 asks of links between a service's own parts ("block fallback
  to classical defaults"). Refused handshakes are counted as `refused_classical` in the
  `tls` source `key exchange` that giong-mcp's `sources` tool reports. A value of
  `GIONG_TLS_KX` giong does not know (a slip such as `post-quantum_only`) is taken as
  `post-quantum-only`, so it refuses rather than lets classical peers through, and the
  refusal and one line on standard error name it; an unknown `GIONG_TLS_SIG` is taken as
  `classical`.
- **giong-http**: WebSocket (RFC 6455) behind the new `websocket` feature, for the server
  (`websocket::upgrade`, `websocket::is_upgrade`, `Config`, `WebSocket`, `Message`,
  `Frame`, `CloseCode`, `CloseFrame`) and, with `client`, for the client
  (`Client::websocket(url)` and `WebSocketBuilder`, over TCP or TLS), with
  permessage-deflate (RFC 7692) on giong-flate (`Compression::Off`, `Shared` or
  `Dedicated`) and no third-party crate. giong answers pings, pings quiet peers and
  closes those that stay quiet, fails peers that break the protocol with the right close
  code, checks the `Origin` of browsers (same host by default), limits message size and
  the queue for slow peers, sends one encoded `Frame` to many connections without a copy
  each, and writes the answers to a burst of messages at once. New codes `GIONG-E1125` to
  `E1134`. Every case of the Autobahn TestSuite passes, server and client, in every
  compression mode (`giong-http/autobahn/`); the frame parser has a fuzz target. Benchmarks
  against Bun, fastwebsockets, tokio-tungstenite and gorilla/websocket:
  `bench/websocket.sh`, results in `bench/results/websocket/`.
- **giong-web**: the `websocket` feature re-exports giong-http's `websocket` module for
  routes.
- **giong-flate**: `Deflate::flush`, a sync flush that ends the output on a byte boundary
  so that what was compressed so far decodes on its own (as zlib's `Z_SYNC_FLUSH`), and
  `Deflate::with_window`, a compressor whose matches reach back at most `1 << bits` bytes,
  for a peer with a smaller window.

### Changed

- **giong-flate** decompresses 1.57 times as fast: 806 MB/s against 514 before over the
  Silesia corpus (one stream, level 6), 1.47 to 2.44 times miniz_oxide's speed on every
  file, and 0.88 times libdeflate's (from 0.59). The decoder now follows libdeflate's
  design in safe Rust: table entries that consume a symbol and its extra bits in one
  step, a branchless 64-bit refill, the next entry looked up ahead, and matches copied 16
  or 32 bytes at a time. `inflate`, `zlib::decompress` and `gzip::decompress` decode
  straight into the result buffer (gzip sizes it from the trailer, held to 1,032 times
  the input), and `Inflate` allocates its 32 KiB window only when a stream is decoded in
  pieces. gzip bodies of 1 KiB to 1 MiB take 22% to 45% less time
  (`bench/results/flate`). No API changed.
- **giong-flate** computes CRC-32 (gzip) and Adler-32 (zlib) with the processor's vector
  instructions on x86-64, chosen at run time: CRC-32 by carry-less multiplication
  (VPCLMULQDQ on AVX-512, else PCLMULQDQ) and Adler-32 with AVX512-VNNI, else AVX2; the
  table code stays for other processors. With AVX-512, CRC-32 goes from 1.7 to 74-121
  GB/s in cache and Adler-32 from 4 to 54-113 GB/s (0.81-1.14 and 0.68-1.01 times
  libdeflate's speed); a gzipped 1 MiB JSON body decompresses in 46% less time
  (`bench/results/flate-checksums`). Without AVX-512 (PCLMULQDQ and AVX2 only), CRC-32
  reaches 30.7-32.3 GB/s and Adler-32 41-49 GB/s in cache, 0.26-0.53 times libdeflate's AVX-512 code:
  measured on the same processor with a build by Rust 1.85, which leaves the AVX-512 code
  out, not on a processor without AVX-512. This code, in `src/checksum/simd.rs`, is the one
  part of the crate that uses `unsafe` (each function is compiled for instructions the
  processor is checked for first); it runs under Miri for PCLMULQDQ/AVX2 and AVX-512.
  The AVX-512 code needs Rust 1.89 to build; older compilers build the rest the same.
- **giong-quic**: on the native engine (`unstable-native-quic`), a receiver sends MAX_DATA and
  MAX_STREAM_DATA once an eighth of the window was read, not half. A sender held back by a
  small window gets new credit within a round trip: 10 MB through 16 KiB stream and 64 KiB
  connection windows on a 10 Mbit/s, 30 ms path took 38 s, now 23 s (quinn-proto: 23.6 s).
  Bulk transfer in memory is unchanged (1489-1561 MB/s before and after).
- **giong-http** (client), **giong-grpc** and **giong-web** compress and decompress with
  giong-flate, Gióng's own deflate, instead of miniz_oxide. miniz_oxide is no longer a
  dependency of any of them; it stays only as a referee in their tests.
  - giong-web's `Compression`: 12% to 60% less time per gzipped body than with miniz_oxide,
    output the same size or smaller except 4 bytes (0.3%) on a 1,400-byte body that barely
    compresses (`bench/results/web-fast-gzip/giong-flate`). `fast-gzip` (libdeflate) is
    still faster for the bodies it takes, by 9% to 53%.
  - giong-http's client checks the Adler-32 trailer of a `Content-Encoding: deflate` (zlib)
    body and refuses a body whose trailer is wrong or cut short.
  - giong-grpc refuses a gzip message with bytes after the end of its deflate stream.
- **giong-mcp** and **giong-cli** read and write JSON with giong-json instead of serde_json.
  giong-mcp's own dependencies go from 9 crates to 5 (serde_json, serde_core, itoa, memchr
  and zmij leave; giong-json joins) and giong-cli's from 11 to 3. The JSON they read is now
  read as strictly as giong-json reads it: a JSON-RPC request to giong-mcp, or a file
  giong-cli reads such as `.mcp.json`, that repeats a key is refused with a parse error
  where serde_json kept the last value. Objects keep their keys in the order written.
- **giong-web**: `Req::json` and `json()` read and write with giong-json, Gióng's own JSON,
  instead of serde_json, which is no longer a dependency of giong-web. Reading is stricter:
  - A body whose object repeats a key gets `400` (`GIONG-E1207`, detail `GIONG-E4306`), so
    that two programs that read the same body cannot see different values.
  - Nesting deeper than 128 gets `400` (`GIONG-E4305`).
  - A struct sent as an array of its fields gets `422` (`GIONG-E4309`).
  - A number too large for an `f64` is refused.
  - Floats are read correctly rounded. Before, a float could be one unit in the last place
    off unless the application turned on serde_json's `float_roundtrip`.
  - The detail of a `400` or `422` now quotes giong-json's error, with its code, line and
    column, in place of serde_json's text.
  - `json()` answers `500` for a NaN or infinite float, which serde_json wrote as `null`.
  - On giong-web's own bodies, writing is 1.43 to 1.73 times as fast and reading a small
    body 1.35 times (`bench/results/web-json`).
- **giong-tls**, **giong-quic**: X25519, the classical half of X25519MLKEM768 and the
  plain X25519 group, is now giong's own (`src/pq/x25519.rs`) instead of *ring*'s:
  assembly with `mulx`/`adcx`/`adox` on x86-64 processors with BMI2, ADX and AVX2, Rust
  elsewhere, constant time, no new dependency. A server's side of a key exchange takes
  26.4 µs instead of 48.6 (aws-lc-rs: 26.3), a client's 28.2 instead of 49.1 (aws-lc-rs:
  25.7, still about 10% faster than giong). A full post-quantum TLS 1.3 handshake takes
  10% less time than before and a resumed one 16% less; against tokio-rustls on
  aws-lc-rs giong-tls now runs 13.6% fewer instructions for a full one (it ran 2.7% more)
  and is 19% faster (`bench/results/x25519`). It passes every Wycheproof X25519 case
  (518), matches *ring* under fuzzing (`x25519_reference`) and in handshakes both ways
  over TLS 1.3 and 1.2. The cost: a table of 39 KiB for public keys, built once per
  process, so the first key exchange of a process takes about 0.35 ms more.
  `GIONG_TLS_KX=classical` keeps *ring*'s X25519. No API change.
- **giong-tls**, **giong-quic**: the ML-KEM-768 of the post-quantum key exchange runs
  code for AVX2 on processors that have it (with BMI1 and BMI2; asked at run time, no
  build option): its transforms, products, sampling and encodings and Keccak are
  compiled a second time from the same safe text, and Keccak runs on four states at
  once, with AVX2 intrinsics, where the matrix and the noise can be sampled side by
  side. A key pair, an encapsulation and a decapsulation together take 44 µs and
  555,000 instructions instead of 71 µs and 1,112,000, level with aws-lc-rs' ML-KEM-768
  on the same machine (42 µs, 556,000). A post-quantum handshake, client and server
  together, runs 4.56 M instructions instead of 5.12 M (−11%) and a resumed one 2.99 M
  instead of 3.55 M (−16%); tokio-rustls with aws-lc-rs runs 4.6% and 3.6% fewer than
  that, where it ran 15% and 19% fewer. Without AVX2, and on other architectures, the
  code is the one of before, and a key exchange takes 3% to 5% less time there because
  secrets are now wiped eight bytes to a volatile write instead of one. NIST's vectors,
  Go's accumulated vectors and the fuzz target against libcrux check both codes.
  `bench/results/tls-handshake`.
- **giong-tls**, **giong-quic**: ML-DSA verification and ML-KEM-768 are faster than
  aws-lc-rs' on every operation measured, where they lost before. The NTTs, the
  products of the NTT domain and the sampling of the matrix have AVX2 code of their own
  (intrinsics, eight or sixteen coefficients a register), ML-DSA unpacks its keys and
  signatures at fixed widths, and Keccak on four states has a third copy compiled for
  AVX-512VL, built by Rust 1.89 and later (`build.rs` asks the compiler's version; older
  compilers, down to 1.80, build everything else as before) and run where the processor
  has it. Every new kernel gives the plain code's numbers bit for bit, which unit tests
  and Miri check. On the same VM in the same hour: one ML-DSA-65 verification takes
  27.2 µs instead of 54.4 (aws-lc-rs 39.9; 35.6 with AVX2 but not AVX-512VL), and a
  client's full handshake with an ML-DSA-65 chain 194 µs instead of 302, less than with
  ECDSA P-256 (242) and than rustls on aws-lc-rs with the same chain (240). An
  ML-KEM-768 key exchange takes 22.8 µs instead of 36.0 (aws-lc-rs 35.8; 26.5 with AVX2
  alone): key pair 7.7, encapsulation 8.8, decapsulation 6.4 µs, where the key pair and
  the encapsulation took 15% and 23% longer than aws-lc-rs'. A post-quantum handshake,
  both ends, takes 337 µs full and 206 resumed instead of 359 and 219, 10% and 18% less
  than tokio-rustls with aws-lc-rs. `bench/results/mldsa`, `bench/results/tls-handshake`,
  and the run before this change in `bench/results/pq-avx/before`.
- **giong**: an io_uring worker makes less of its receive buffer pool resident. The ring of
  whole buffers now counts the buffers its readers still hold against its target, so the ring
  and its readers together stay within it, instead of the ring being refilled to its full
  target on top of them (the kernel takes ring entries in order, so every buffer that passes
  through a ring becomes resident); at least a quarter of the target stays in the ring for the
  next batch, and the target still doubles when the ring runs dry. The packed ring starts with
  4 buffers instead of 16. The HTTP server of `bench/run.sh` holds 4.10 MB after load instead
  of 4.65 MB on one core (Tokio: 3.93 MB), 7.85 instead of 8.52 MB at 200 connections, and
  5.98 instead of 6.61 MB on two cores; the pool's resident pages go from 168 to 92. On a
  Linux arm64 runner: 3.6 instead of 4.1 MB on one core (Tokio: 3.3), 5.4 instead of 6.2 MB
  on two. Requests per second are unchanged except the `users` route, 0.25-0.36% lower on
  arm64, and `bench/instr` counts move by at most 0.27% (udp-echo +10 instructions per
  datagram). `bench/results/pool-memory/`.
- **giong-postgres**, **giong-mysql**: the statement cache hashes SQL text with a hasher seeded
  once per process that reads eight bytes at a time, instead of SipHash. A query takes 217
  fewer instructions with PostgreSQL (2.3%) and 227 fewer with MySQL (1.7%), counting the
  client and the benchmark's server (`bench/results/sql-hash/`). The cache is bounded by
  `statement_cache_capacity`, so it needs no protection from chosen collisions beyond the
  random seed.
- **giong-tls**: a handshake no longer makes and zeroes room for a whole record (18,437
  bytes) each time rustls has handshake data to hand over, seven times per connection for
  client and server together; it makes the room rustls asks for, a few hundred bytes to a
  few thousand. A new connection runs about 130,000 fewer instructions under callgrind,
  with the post-quantum key exchange and without (5.12 M against 5.25 M for a full
  handshake, 3.55 M against 3.68 M resumed; with X25519 3.84 M against 3.97 M and 2.18 M
  against 2.31 M). That count overstates the gain: the processor zeroes a buffer with one
  repeated instruction that callgrind counts once per byte, and in time the seven fills
  are about a microsecond of a connection's 270 to 600. Requests on an open connection
  and the memory of an idle one measure as before. With the fills gone the counts
  compare as the handshakes do: the post-quantum exchange costs 33% and 63% more
  instructions than X25519, and tokio-rustls with aws-lc-rs runs 15% and 19% fewer than
  giong, not 17% and 22% (`bench/results/tls-handshake`, measured again on a slower
  machine: times there compare with each other only).
- **giong-tls**: a TLS 1.3 server keeps its own key schedule after the handshake (the two
  application traffic secrets, from which a `KeyUpdate` makes the next keys with *ring*'s
  HKDF) and drops rustls' connection state, mostly QUIC fields a TCP connection never uses:
  664 bytes less heap per server connection. 8,000 idle HTTPS connections take 14.1 MiB of
  resident memory instead of 19.3 (1.23 KiB each instead of 1.88, −35%), 8,000 idle HTTP/2
  connections over TLS 32.5 MiB instead of 37.8; heap per idle HTTPS connection in
  `bench/instr` −42% (io_uring) and −40% (epoll). Requests cost the same; a new connection
  costs 0.14% (full handshake) to 0.23% (resumed) more instructions. Clients keep rustls'
  state, which also takes the server's session tickets. `bench/results/tls-schedule/`.
- **giong-http**: idle HTTP/1.1 connections of `Server::serve_tls` now park after
  `Server::park_idle_after` (1 s by default), as those of `Server::serve` do: the connection's
  task ends and its TLS stream, its record keys given back, waits with its receive armed until
  the client sends again. 8,000 idle HTTPS connections take 19.3 MiB of resident memory
  instead of 27.5 MiB (1.90 KiB each instead of 2.98, −36%); heap per idle HTTPS connection in
  `bench/instr` −42% (io_uring) and −40% (epoll), though resident memory there, at 2,000
  connections, goes up 7 to 8%. A request on a busy connection costs 0.1% more instructions
  over HTTPS (+19 to +24 per request), 0.07% fewer over plain HTTP/1.1. Parked connections'
  tasks now also give their memory back when fewer than 64 park and parking then pauses for
  a second, instead of keeping it until the next burst.
  `bench/results/tls-park/`.
- **giong-http, giong-postgres, giong-mysql, giong-redis**: a pooled TLS connection that has
  sat free for a sweep gives back its record keys (1,085 to 1,088 bytes of heap per idle
  connection, measured for the HTTP client, PostgreSQL and Redis pools); they are built again
  with its next record, about a microsecond. The database pools do it in their reaper task,
  the HTTP client in its sweep (at most once a second, on a request), never on the request
  path. `bench/results/tls-park/`.
- **giong-tls**, **giong-quic**: TLS 1.3 and QUIC offer X25519MLKEM768 first (RFC 10024), on
  servers and clients: X25519 combined with ML-KEM-768, so that a connection recorded today
  stays secret from an attacker who gets a quantum computer later. Every link giong makes is
  covered when the peer knows the group (the HTTP server and client, HTTP/3, gRPC,
  PostgreSQL, MySQL and Redis over TLS); a peer that does not gets X25519 as before, in the
  same round trips, and TLS 1.2 is unchanged. X25519 stays *ring*'s; ML-KEM-768 and SHA-3
  are giong's own (`src/pq`), with no new dependency and no change to the minimum Rust
  version, checked against NIST's ACVP vectors, the accumulated vectors Go's `crypto/mlkem`
  uses, handshakes with aws-lc-rs both ways, and libcrux's verified ML-KEM-768 byte for
  byte (fuzz targets `mlkem_reference` and `key_shares`).
  A new connection costs more: the ClientHello grows by 1,222 bytes and the ServerHello by
  1,088, and client and server together run 32% more instructions for a full handshake
  (5.25 M against 3.97 M) and 59% more for a resumed one (3.68 M against 2.31 M); measured
  as time, 415 µs against 341 and 291 µs against 211. tokio-rustls with aws-lc-rs' ML-KEM
  runs 17% and 22% fewer instructions than giong for the same handshakes, in the same time
  within noise (`bench/results/tls-handshake`). Requests on an open connection cost what
  they did. `GIONG_TLS_KX=classical` in the environment keeps X25519 first; configurations
  given to `from_rustls` (giong-tls) or `new` (giong-quic) keep their own provider.
- **giong**: the `GIONG-E2004` page's example certificate uses P-384 instead of P-256:
  Chrome and Edge stop trusting chains with a P-256 authority key on 2027-03-15, and Google
  asks servers to move their own keys off P-256.

### Fixed

- **giong**: with pinned workers, giong's own threads (blocking pools, lanes' blocking
  threads, the accept, signal and recording threads) now start with every CPU the process
  may use. Before, a thread started from a worker took that worker's one CPU and widened
  its CPUs only once it first ran, so on a busy machine it could wait its turn on the
  worker's CPU before then.
- **giong**: on macOS, a UDP send on a port the workers share could wait for ever, so a
  server's reply was never sent. The workers' sockets of a port are duplicates of one socket
  there, and a send that met another worker's send holding the socket's send-buffer lock
  failed with `EAGAIN` (because giong passed `MSG_DONTWAIT`) while the socket had room; no
  "writable" event ever follows. Sends on macOS no longer pass `MSG_DONTWAIT`, which never
  kept a send from waiting there anyway (the socket's non-blocking mode does), UDP sockets
  are non-blocking from the start, and a UDP send that still gets `EAGAIN` is tried again
  on a timer (1 ms, doubling to 32 ms) until the kernel takes it.
- **giong**: with io_uring, stream readers could wait forever for a receive buffer while every
  buffer of the pool was free. Once readers that stopped reading had put more data on the heap
  than the pool holds, stream receives took their buffer from the ring of whole buffers only;
  when every free buffer had been lent to the stream ring before that, no receive could take
  one. Readers that read again then all hung, and so did any new connection's reader while the
  stopped readers held the heap. A stream receive now takes from the stream ring when the ring
  of whole buffers can have none.
- **giong**: `observe::take_requests` no longer counts a request that was still in flight when
  request tracing was turned off (or that began in an earlier stretch of tracing). The time it
  spent after the window was not measured, since long polls are no longer timed then, so
  `giong-mcp`'s `slow_requests` could show it as slow for no reason, missing the task that
  had held the worker.
- **giong**: on io_uring, a receive (or any other operation) could fail with a raw
  `ECANCELED` that nobody asked for, about once in a million operations under load
  ([#724](https://github.com/giong-run/Giong/issues/724)). When a scope's deadline fired just
  as its operation finished by itself, the kernel's deferred cancel for that deadline
  (recent kernels, such as 6.18, run deferred task work in batches) could reach the next operation
  that reused the same slot. Operations with a linked deadline now carry a tagged
  `user_data` with a generation of its own, so a late cancel finds nothing.
- **giong-quic**: on the native engine (`unstable-native-quic`), the congestion window grows
  while the window is what holds a sender back. A transmit that found nothing it could send
  left the connection marked application limited, so a bulk sender kept the initial window of
  12,000 bytes. The native driver's send buffers no longer pile up: one was made for every
  batch a shorter datagram ended and none was freed, which cost about a million page faults in
  a 6-second bulk run. Packet records are no longer hashed with SipHash or allocated per
  packet. Bulk throughput on loopback goes from 4.24 to 7.52 Gbit/s, level with the
  quinn-proto engine's 7.62 (`bench/results/quic/native-engine`).
- **giong-quic**: on the native engine (`unstable-native-quic`), a stream the peer cancels
  with RESET_STREAM or STOP_SENDING while the application holds it gives its stream credit
  back once the application lets it go, and so does a stream the application stops reading.
  Such streams stayed until something read them: after as many cancelled requests as the
  stream limit (100 by default), a client could open no more streams. The bytes they held
  unread also come back to the connection's flow-control window. MAX_STREAMS, sent in batches
  of an eighth of the limit, now also goes at once when the peer is that close to its limit or
  sends STREAMS_BLOCKED: a peer that used its whole limit at once was held 4 streams short for
  good.
- **giong-quic**: on the native engine (`unstable-native-quic`), ECN is validated on a
  connection whose client only downloads. The client marked its packets ECT(0) only once the
  handshake was confirmed, and from then on sent ACKs alone, which draw no ACK back: the
  server never acknowledged a marked packet, so it never reported ECN counts and the client
  never validated the path (the interop runner's `ecn` case failed against every server).
  Both sides now mark from the first packet, as RFC 9000 13.4.2 describes, so the handshake's
  own ACKs validate the path. Only datagrams that carry an ack-eliciting packet count toward
  the ten test packets, and testing stops at the first PTO: on a path that drops marked
  packets the probes go unmarked, which costs each side one PTO (2 s of virtual time in the
  new test) instead of stalling the handshake.
- **giong-quic**: on the native engine (`unstable-native-quic`), every PATH_CHALLENGE on
  the path gets its PATH_RESPONSE (up to the newest four owed), each in a datagram padded
  to 1,200 bytes. Only the last one was answered, and ngtcp2, which sends two at once on a
  new path, was left with one unanswered (the interop runner's rebind cases).
- **giong-quic**: on the native engine (`unstable-native-quic`), a client follows the
  Source Connection ID of the server's Initials until one brings handshake data, then
  takes no Initial or Handshake packet from another ID (RFC 9000, 7.2). msquic's server,
  under loss, ACKs a ClientHello it cannot read yet from the client's own Destination
  Connection ID and sends its ServerHello from another ID: the client could fail the
  handshake with "initial_source_connection_id does not match", or, holding on to the
  first ID, time out.
- **giong-quic**: on the native engine (`unstable-native-quic`), connections get through heavy
  loss. A PTO resent the data of the two oldest packets in flight and left it in them, so the
  same old packets (an MTU probe, a CRYPTO packet already resent) were picked at every PTO and
  a response sent after them never went again: the connection idled out. A PTO now takes the
  data out of the two oldest packets that still carry some. The handshake also resends its
  CRYPTO data before the PTO, twice per connection at most, when the peer shows it lost ours
  (RFC 9002, 6.2.3): a server that receives the client's CRYPTO data again, a client that
  receives Handshake packets before it has the keys for them. Over 2000 simulated requests
  through 30% loss both ways with a 60 s idle timeout (the interop runner's handshakeloss
  case), 3 stalled for good before and none now; p99 virtual time 15.4 s, now 8 s.
- **giong-quic**: on the native engine (`unstable-native-quic`), a connection this side closed
  because of an error in what the peer sent says which error (`GIONG-E3602` and
  `GIONG-E3603`: "detected an error with protocol compliance: reserved header bits set", as
  quinn-proto words it), not only "closed". "closed" stays for a close by the application.
- **giong-quic**: on the native engine (`unstable-native-quic`), a server reads no 1-RTT
  packet before its handshake is complete (RFC 9001, 5.7): up to four wait and are read
  once it is. It read and acknowledged them, and a client that takes an acknowledged 1-RTT
  packet as handshake confirmation (msquic) dropped its Handshake keys, so a lost client
  Finished was never sent again and the connection hung until its idle timeout (the
  interop runner's handshakeloss and handshakecorruption cases against msquic's client).
- **giong-quic**: on the native engine (`unstable-native-quic`), a PATH_RESPONSE goes in a
  datagram of its own padded to 1,200 bytes, as RFC 9000 (8.2.2) requires, within the
  anti-amplification limit. It rode in the next packet unpadded, and a peer that wants a
  full-size response to validate the path (quiche) kept it unvalidated after a NAT
  rebinding: it challenged again, then sent only ACKs until the connection idled out (the
  interop runner's rebind cases against quiche).
- **giong-quic**: on the native engine (`unstable-native-quic`), both probes of a probe
  timeout during the handshake carry the unacknowledged CRYPTO data, where the second was a
  bare PING (RFC 9002, 6.2.4). Through 30% loss both ways (2000 seeded runs of a small
  request), p99 time to the response drops from 8 s to 5 s and the slowest from 88 s to 27 s.
  msquic's server, given only the PING, answered from the client's own Destination
  Connection ID before sending its ServerHello from another, which the interop runner counted
  as two handshakes.
- **giong-quic**: on the native QUIC engine (`unstable-native-quic`, off by default) a client
  that moves to another IP address gets new address tokens for it once the server has
  validated the new path; a token is spent only once its connection exists; and a client's
  CONNECTION_CLOSE during the handshake is padded to 1,200 bytes even when its last packet
  space has nothing to send.
- **giong-quic**: on the native engine (`unstable-native-quic`), packet traces follow a
  connection through its new connection IDs. A 1-RTT packet coalesced after an Initial in one
  datagram (RFC 9000 allows it) is read as padding by Wireshark, so the NEW_CONNECTION_ID
  frames a client sent with its handshake Finished were invisible, and every packet later
  sent to one of those IDs (after a NAT rebinding, say) belonged to no connection the trace
  knew of. The QUIC interop runner's rebind and keyupdate cases failed on it. 1-RTT packets
  now go in a datagram of their own, one more datagram per handshake. A server whose client
  only went through a NAT rebinding also keeps the connection ID it sends to, as RFC 9000
  (9.5) allows when the client kept its own; a client that moves on purpose comes with a new
  ID and still gets a new one back.
- **giong-quic**: on the native engine, a client still waiting for HANDSHAKE_DONE puts a
  1-RTT ACK in its Handshake probes. Its ACK-only packets never went again, and the server,
  which no longer reads Handshake packets, heard nothing and backed its PTO off to the idle
  timeout (found by the 30% loss scan, one stall in 2000 requests).
- **giong-quic**: `ServerConfig::new` and `ClientConfig::new` (`unstable-rustls`) take a TLS
  configuration whose only cipher suites are ones other than AES-128-GCM, such as ChaCha20
  alone; Initial packets use AES-128-GCM whatever the handshake picks (RFC 9001 section 5.2).
  They were refused with `GIONG-E3601`.

### Security

- **giong-postgres**, **giong-mysql**, **giong-quic**, **giong-compat**: no version
  requirement admits a release with a RustSec advisory any more, so a service that
  resolves its own lockfile cannot get one through giong: `ring` 0.17.14 (was 0.17,
  which admitted the AES overflow panic of RUSTSEC-2025-0009), `bytes` 1.11.1 in
  giong-quic (RUSTSEC-2026-0007), `tokio` 1.53.3 for giong-compat's `tokio` feature
  (RUSTSEC-2021-0124, 2023-0001, 2023-0005, 2025-0023, 2026-0386). Cargo.lock is
  unchanged. `scripts/advisory-floors.py` checks every requirement of the published
  crates against every release it admits, on each dependency change and every 15
  minutes; when an advisory applies, the supply-chain workflow repairs the requirement or
  the lock itself and opens the pull request, so a fix can ship within the hour.
- **giong-tls**: a test pins that a giong server answers a ClientHello that lists
  X25519MLKEM768 first but carries only an X25519 key share with a HelloRetryRequest for
  X25519MLKEM768, so it cannot be steered to classical key exchange the way
  RUSTSEC-2026-0349 allowed with rustls clients.
- **giong-tls**, **giong-quic**: the post-quantum half of X25519MLKEM768 (giong's own
  ML-KEM-768 and SHA-3) is checked for constant time on every change, as the compiler
  builds it with the release profile: run under Valgrind's memcheck with its secrets
  marked undefined, it takes no branch or memory address from a secret,
  and contains no division instruction (`scripts/ct.sh`). Key generation, encapsulation,
  decapsulation of valid and changed ciphertexts, and SHA-3/SHAKE pass; planted leaks (a
  branch in the decapsulation's final selection, a division in compression) are caught.
- **giong**: the DNS resolver sizes the records it reads by the bytes of the answer, not by the
  count in its header: a spoofed 30-byte answer claiming 65,535 records reserved 3.2 MB before it
  was dropped (the pattern of hickory-proto's RUSTSEC-2026-0491), now 31 KB. Duplicate addresses
  in a large answer are dropped by a set, so an answer of 4,000 records costs 0.7 ms instead of
  4.1 ms. Found by the new known-attack tests (`tests/attacks_dns.rs`, `docs/ATTACKS.md`), which
  also hold forged datagrams before the answer, CNAME loops and chains, compression pointer
  loops and answers truncated over TCP to their bounds.
- **giong-http**: an HTTP/3 request the client cancels (`STOP_SENDING` on its stream, RFC 9114
  section 4.1.1) drops its handler at once, as over HTTP/2. Before, the handler of a request
  received whole ran to its end and kept the stream's credit, so a client could cancel requests
  as fast as it sent them and leave all their work running: the rapid reset of CVE-2023-44487
  carried over to HTTP/3, bounded only by the stream limit. Found by the new known-attack suite
  (`giong-http/tests/attacks`, `docs/ATTACKS.md`).
- **giong-tls**, **giong-quic**: the constant-time check (`scripts/ct.sh`) now also runs
  ML-DSA key generation, loading an expanded key and signing with the key and the random
  bytes marked secret: no branch, memory address or division depends on
  them. A planted leak (the rejection of an attempt decided on a secret) is caught.
- **giong-mysql**: a server's RSA public key whose PEM end line overlapped its begin line
  (`-----BEGIN X-----END X-----`) made the client panic while reading it. The key is asked of the
  server only on a local connection without TLS, so it took a hostile local server. The end line
  is now looked for after the begin line, and the key reader has a fuzz target of its own
  (`giong-mysql/fuzz`, `public_key`), which found the panic within seconds before the fix. Found
  by the new fuzz coverage report (`scripts/fuzz-coverage.sh`, `docs/FUZZ_COVERAGE.md`), which
  showed the reader was reached by no fuzz target.
- **giong-quic** (native engine, `unstable-native-quic`): four bounds found by the new
  known-attack tests (`giong-quic/src/native/conn/tests/attacks.rs`, `docs/ATTACKS.md`), none
  in a released default:
  - Out-of-order stream and CRYPTO data is kept as joined ranges of received bytes, at most
    1,024 gaps per stream; past that the connection closes with `INTERNAL_ERROR`, as in
    quinn-proto's fix for RUSTSEC-2026-0185 and RUSTSEC-2026-0341. Before, 6-byte pieces with
    1-byte gaps across the 8 MiB connection window made one connection hold 201 MB and spend
    34.6 s of CPU; now it is refused after 1,025 pieces, 92 KB and 0.3 ms. Joining ranges copies
    the smaller side and finding them is logarithmic, so no order of pieces costs a scan. An
    8 MiB transfer runs 5.9% fewer instructions.
  - Each queued DATAGRAM counts its place in the queue against `datagram_buffer`, so empty
    ones are not free (RUSTSEC-2026-0342): 10 million empty DATAGRAM frames held 537 MB, now
    133 KB.
  - A stream has at most one `Readable` and one `Writable` event waiting, and MAX_DATA or
    MAX_STREAM_DATA that raises nothing wakes no one: 4 million empty STREAM frames queued
    168 MB of events, now 1 KB.
  - STREAM_DATA_BLOCKED naming a stream past the limit closes with `STREAM_LIMIT_ERROR`, and
    on a send-only stream with `STREAM_STATE_ERROR` (RFC 9000, 4.6 and 19.13).
- **giong-tls**, **giong-quic**: the constant-time check (`scripts/ct.sh`) now also runs
  the new X25519 (public keys, shared secrets and both together, the assembly and the
  portable code) with the private key marked secret: no branch, memory address or
  division depends on it.
- **giong-postgres**: an MD5 password is no longer sent over a connection to another machine
  without TLS, as a clear-text one already was not: the salted MD5 answer lets anyone who reads
  it guess the password offline at one MD5 per guess (PostgreSQL 18 deprecates MD5 passwords).
  Connecting fails with `ErrorKind::Auth` and says how to fix it; `require_auth=md5` (or
  `Config::require_auth` naming `AuthMethod::Md5`) allows it again. Unix sockets, loopback
  addresses and TLS connections are unchanged.
- **giong-redis**: a password is no longer sent in clear text to another machine. With a
  password, a `redis://` connection to anything but a loopback address or a Unix socket
  fails as it opens (`GIONG-E3201`), before anything is sent, since anyone on the path
  could read the `AUTH`; giong-postgres and giong-mysql already keep this promise. To
  migrate, use `rediss://`, or, on a network you trust, add `?tls=disable` to the URL
  (`Config::tls(Tls::Disable)` in code).
- **giong-tls**: a peer that asks for key updates again and again (`KeyUpdate` with
  `update_requested`) while it never reads no longer makes the connection queue an answer per
  request: as RFC 8446 section 4.6.3 allows and rustls does, requests that arrive while an
  answer waits and no data was sent change nothing more. Before, giong-tls' own record layer
  queued a 27-byte record per request, without bound: 310,000 requests held 8.4 MB, now 66 KB
  (the input not yet read). Found by the new known-attack tests
  (`giong-tls/src/records/tests/attacks.rs`, `giong-tls/tests/attacks.rs`, `docs/ATTACKS.md`).
- **giong-tls**: a key vault for TLS 1.3 records, off by default: `TlsAcceptor::key_vault` and
  `TlsConnector::key_vault` with `KeyVault::Preferred` or `KeyVault::Required` (`GIONG-E2014`
  without PKU, `GIONG-E2015` for a connection whose keys rustls keeps), or `GIONG_TLS_VAULT=on`. The
  record keys (expanded AEAD keys, key bytes and IVs) and a server's traffic secrets move into
  memory that an ordinary read cannot reach: pages tagged with a memory protection key (Intel
  and AMD PKU) that the thread's PKRU register denies except while records are sealed or
  opened, from `memfd_secret` where the kernel allows it (out of the kernel's direct map, never
  swapped or dumped) and sealed with `mseal`. A buffer over-read or a use-after-free anywhere
  else in the process faults instead of reading a key. Each thread has its own key and arena;
  one PKRU gate covers every record of one read or one write. Without PKU (arm64, Valgrind)
  the vault keeps `memfd_secret` and the sealing; without `memfd_secret` it keeps PKU on
  ordinary pages.

## [1.6.9] - 2026-12-03

Own code under the runtime. The io_uring driver, sockets, TLS 1.3 records, the `.proto`
compiler and the database clients' secret wiping are now Gióng's own instead of the
`io-uring`, `socket2`, `protox` and `zeroize` crates; rustls still does every TLS handshake
and checks every certificate. An HTTPS request takes 13.3% fewer instructions and 4 fewer
allocations (12 to 8); an idle HTTPS connection holds 2,764 bytes of heap instead of 5,004
(8,000 of them: 27.7 MiB of resident memory instead of 44.7), and an idle HTTP/2 connection
over TLS 3,970 bytes instead of 6,211. `GIONG_TLS_RECORDS=rustls` keeps every connection on
rustls' record layer. giong-grpc-build compiles `.proto` files with its own parser and linker
(28 dependencies to 11, 37% less time, the same descriptors byte for byte) and refuses what
`protoc` refuses and protox let through. `TcpStream::set_keepalive` and `set_user_timeout`
are new, with `GIONG-E0112`. The native QUIC engine (`unstable-native-quic`, off by default)
gains loss recovery, congestion control, migration, 0-RTT and its own endpoint, passes h3spec
86 of 86, and runs the public API with `GIONG_QUIC_ENGINE=native`; without the feature nothing
changes. giong-flate, deflate, zlib and gzip of our own, lands unpublished. Methods are added;
no API is removed or changed.

### Added

- **giong-flate** (new crate, not on crates.io yet): deflate, zlib and gzip in safe Rust with
  no dependencies, whole or in steps, with an output limit on every way to decompress
  (decompression bombs are refused with `GIONG-E4203`) and coded errors `GIONG-E4201` to
  `GIONG-E4206`. On the Silesia corpus it beats miniz_oxide, which giong-http and giong-web
  use today, at every level on compression speed (1.03 to 1.25 times) and decompression
  speed (1.08 to 1.34 times); level 1 output is 9.9% smaller, other levels within 0.3%.
  8 KiB JSON bodies compress in 12.4 µs at level 1 against 16.0 µs. Checked against
  miniz_oxide both ways and by two fuzz targets; raw data and losses in
  `bench/results/flate`.
- **giong-quic**: the native QUIC engine (`unstable-native-quic`, off by default, work in
  progress) gains key updates of its own, Retry, version negotiation, 0-RTT, DATAGRAM frames
  (RFC 9221), spare connection IDs, stateless resets, path validation and migration, an
  endpoint that routes by connection ID, and stream priorities. With the feature on,
  `GIONG_QUIC_ENGINE=native` in the environment runs `Endpoint`, `Connection` and the streams
  on it instead of quinn-proto; giong-quic's and giong-http's HTTP/3 tests pass on it. Without
  the variable nothing changes.
- **giong-quic**: the `unstable-native-quic` feature (off by default) builds Gióng's own QUIC
  engine, work in progress: frames, transport parameters, packet number spaces, the TLS 1.3
  handshake through rustls, streams and flow control, interoperating with quinn-proto both
  ways and over UDP on giong. The public API still runs on quinn-proto; the native engine
  takes over only once it beats quinn-proto on every measurement.
- **giong-quic**: the native QUIC engine (`unstable-native-quic`, off by default, work in
  progress) gains loss recovery (RFC 9002) with NewReno and CUBIC congestion control, pacing,
  path MTU discovery (DPLPMTUD, RFC 8899) and ECN (counts in ACKs, validation of the path,
  CE marks as congestion). Moving 31 MiB over one stream in memory takes it 446.2M
  instructions, quinn-proto 564.1M (callgrind, `bench_engines`). The public API still runs on
  quinn-proto.
- **giong**: `TcpStream::set_keepalive(Option<Keepalive>)` turns TCP keepalive on with the
  given idle time, probe interval and number of probes, or off; `TcpStream::set_user_timeout`
  (Linux) bounds how long sent data may go unacknowledged (`TCP_USER_TIMEOUT`). A client
  holding idle connections notices a peer that vanished without a third-party socket
  crate. Values some kernel would refuse are refused first with
  `GIONG-E0112` (`Code::TcpOptionOutOfRange`), leaving the socket unchanged.

### Changed

- **giong**: the io_uring driver runs on giong's own binding (`src/sys/uring.rs`) instead
  of the `io-uring` crate, which leaves giong's dependencies (it stays a test
  dependency: a test checks that each of the 32 kinds of submission entry giong builds is
  byte for byte the entry that crate builds). The ring keeps its own copies of the
  submission tail and the completion head instead of making a queue view, with a load
  and a store of the shared indices, at every use. Nothing changes in the API or in
  behaviour.
- **giong-grpc-build**: `.proto` files are compiled by the crate's own parser and linker
  instead of protox, which takes 17 crates out of every build that generates code (28
  dependencies to 11; a clean build of the crate takes 5.8 s instead of 9.2 s). The
  descriptors, so the generated code, are the same as before byte for byte: checked on the
  280 files of protobuf 21.12 and googleapis that protox compiles, and on the repository's
  own. Compiling them takes 37% less time (25% in a debug build script); numbers in
  `bench/results/own-proto`. It also refuses what `protoc` refuses and
  protox let through: overlapping reserved and extension ranges, two extensions with one
  number, `packed` on a field that cannot be packed, a proto2 enum in a proto3 message, a
  proto3 extension that is not a custom option, `allow_alias` with no alias, a field named
  in `reserved`, and `map_entry` set by hand. Messages nest at most 100 deep. A new fuzz
  target, `proto_files`, runs the compiler and the code generator on arbitrary files.
- **giong-postgres**, **giong-mysql**, **giong-redis**: passwords and what is derived from
  them (SCRAM keys, MD5 and SHA scrambles, RSA-OAEP padding) are wiped by each crate's own
  `secret` module instead of the `zeroize` crate, which leaves their dependencies. The
  wipe is the same: volatile writes of zeros followed by a compiler fence, so they are not
  removed as dead stores; a `Vec` or `String` is wiped to its whole capacity. Nothing
  changes in the API or in behaviour.
- **giong**: sockets are giong's own (`src/sys/socket.rs`: creation closed on exec, the
  options giong sets, IP and Unix addresses on Linux, macOS and Windows) instead of the
  `socket2` crate, which leaves giong's dependencies; it stays a test dependency, so the
  tests still make sockets with another implementation. Nothing changes in behaviour.
- **giong-postgres**, **giong-mysql**, **giong-redis**: keepalive and `TCP_USER_TIMEOUT`
  are set through `TcpStream::set_keepalive` and `set_user_timeout`, with the same values
  as before (a vanished server is noticed after about a minute); `socket2` leaves their
  dependencies.
- **giong-cli**: `giong dev` makes the listening sockets it hands to the service with its
  own few system calls; **giong-mcp** tells a stale Unix socket file on Windows with a
  Winsock connect of its own. Neither depends on `socket2` any more.
- **giong-http**: an HTTP/2 connection over TLS with no stream open gives its expanded record
  keys back after `Server::park_idle_after` (1 s by default), as an HTTP/1.1 one does, and
  builds them again with the next record. An idle HTTP/2 connection over TLS holds 3,970 bytes
  of heap instead of 5,058 (bench/instr `idle-h2-tls`), and 8,000 of them take 38.1 MiB of
  resident memory instead of 45.2 (54.3 before giong-tls encrypted its own records;
  `bench/results/h2-tls-rest/`).
- **giong-tls**: after a TLS 1.3 handshake, giong-tls encrypts and decrypts the records
  itself, with *ring*'s AES-GCM and ChaCha20-Poly1305 as rustls does, instead of through
  rustls' general connection; rustls still does every handshake and checks every
  certificate. Peers and programs see no difference: alerts, key updates (asked for, and
  before a key reaches the suite's record limit), session tickets and `close_notify` work as
  with rustls. An HTTPS request takes 13.3% fewer instructions (12.8% on epoll) and 4 fewer
  allocations (12 to 8). TLS 1.2, configurations from `from_rustls` without
  `enable_secret_extraction` and connections kernel TLS takes stay with rustls, and
  `GIONG_TLS_RECORDS=rustls` keeps every connection there. The fuzz target `records` checks
  the new record layer (`bench/results/tls-records/`).
- **giong-http**: an idle HTTPS/1.1 connection gives its expanded record keys back after
  `Server::park_idle_after` (1 s by default) and builds them again when data comes. With the
  record layer above, an idle HTTPS connection holds 2,764 bytes of heap instead of
  5,004 (bench/instr `idle-https`), and 8,000 of them take 27.7 MiB of resident memory
  instead of 44.7 (`bench/tls-idle.sh`, one worker); an idle HTTP/2 connection over TLS
  holds 18.6% less heap (6,211 to 5,058 bytes).

### Fixed

- **giong-quic**: the native QUIC engine (`unstable-native-quic`, off by default) refuses
  packets with reserved header bits set, sends a CONNECTION_CLOSE during the handshake in every
  packet space it has keys for (a client could not read one sent only in 1-RTT), and stops
  reading packets once it is closing. HTTP/3 on it now passes h3spec 86 of 86 and
  `scripts/h3-interop.sh` (Chromium, aioquic).

## [1.6.8] - 2026-12-02

Security floors and Postgres COPY. giong-quic and giong-tls no longer accept dependency
versions that have published security fixes: quinn-proto 0.11.19 (a single `MAX_STREAM_DATA`
frame could make a server open up to 2^40 streams), rustls 0.23.46, rustls-webpki 0.103.16 and
webpki-roots 1.0.10. A fresh `Cargo.lock` already picked these; the floors stop an older lock
from keeping the vulnerable ones. giong-postgres adds `COPY ... FROM STDIN` and
`COPY ... TO STDOUT` behind the new `copy` feature, which is off by default. Data streams through
with at most 256 KiB held each way: loading a 1000 MiB file used 0.49 s of client CPU and
4.5 MiB peak RSS (Bun 1.4.4: 1.05 s and 36.3 MiB), and ran 3.3x faster than batched `INSERT`.
Methods are added behind a feature that is off by default; no API is removed or changed.

### Added

- **giong-postgres**: `COPY`, behind the new `copy` feature (off by default; without it
  nothing of it is compiled). `Client::copy_in` (and `Transaction::copy_in`) starts
  `COPY ... FROM STDIN`: `CopyIn::send` streams the data, buffering at most 256 KiB in front
  of the socket, and `CopyIn::finish` returns the rows copied; a dropped `CopyIn` copies
  nothing and leaves the connection usable. `Client::copy_out` starts `COPY ... TO STDOUT`:
  `CopyOut::chunk` returns the data as it arrives, and the client stops reading from the
  server while 256 KiB wait, so the output is never held whole. SQL that is not one such
  `COPY` is refused before sending (`GIONG-E3011`).

### Security

- **giong-quic**, **giong-tls**: the lowest dependency versions the crates
  accept now leave out releases with published security fixes, so an older `Cargo.lock` can
  no longer keep a vulnerable version under them. quinn-proto 0.11.19 (was 0.11.15) fixes
  [RUSTSEC-2026-0523](https://rustsec.org/advisories/RUSTSEC-2026-0523.html), one
  `MAX_STREAM_DATA` frame naming a high bidirectional stream that made a server open every
  stream below it (up to 2^40 for `accept_bi`), and
  [RUSTSEC-2026-0524](https://rustsec.org/advisories/RUSTSEC-2026-0524.html), an unbounded
  Retry token on the client. rustls 0.23.46 (was 0.23.33) carries four fixes, among them a
  1 GB pre-authentication allocation in certificate decompression. rustls-webpki 0.103.16
  (was 0.103) and webpki-roots 1.0.10 (was 1) stop trusting the distrusted emSign
  certificates ([RUSTSEC-2026-0382](https://rustsec.org/advisories/RUSTSEC-2026-0382.html),
  [RUSTSEC-2026-0381](https://rustsec.org/advisories/RUSTSEC-2026-0381.html)). A new
  giong-quic test sends the RUSTSEC-2026-0523 frame inside a real connection: the server
  closes it with `STREAM_LIMIT_ERROR` and hands out no streams past its limit (with
  quinn-proto 0.11.18 it handed out 34 against a limit of 8). No API change; a fresh
  `Cargo.lock` already resolved to the fixed versions.

## [1.6.7] - 2026-12-02

Timers and pinned workers. A timer further away than the timer wheel's range (795 days),
such as a `Duration::MAX` timeout, no longer holds back other timers: while one was armed, a
timer crossing the next 12.4-day mark of a runtime's life fired up to 795 days late. With
workers pinned (the default), giong's own threads and child processes no longer share the
one CPU of the worker that started them: 20 CPU-heavy `spawn_blocking` jobs from a busy
worker take 1.43-1.51 s instead of 2.88-2.97 s, and a child running four CPU-bound loops
no longer takes 1.94-2.08 s where 0.53-0.56 s will do. On io_uring, spawning and awaiting a
task takes 5.5% fewer instructions and `yield_now` 8.4%. `Builder::balance_by_cpu_time`, off
by default, lets balanced listeners place connections by recent CPU time (short connections
next to a hot one: p99 508 to 198 µs). A lane thread no longer dies on a panic after its
closure, and with `unstable-grants` lane closures run under the caller's grant. One method
is added; no API is removed or changed.

### Added

- **giong**: `Builder::balance_by_cpu_time`, off by default: balanced listeners
  (`TcpListener::bind_balanced`) then place new connections by how busy each worker has been,
  not only by how many tasks it holds. They first compare the CPU time each worker used in
  the last few milliseconds, less time spent spinning for work, plus the average cost of a
  task for each connection it took on since; only workers within 5% of a core of the least
  busy one are compared by counts of tasks. When every worker is at least 80% busy, a worker
  with clearly less work waiting gets the connection; otherwise counts decide, but never in
  favour of a worker whose task polls take over 25% longer. By counts alone, a worker kept
  busy by one hot connection is preferred for new connections over a worker holding 300 idle
  ones. In `bench/placement.sh` (2 workers, 4 vCPUs), short connections paced next to a hot
  one went from 508 to 198 µs at p99 and the hot connection got 9% more done; with 6 hot and
  18 light connections arriving in random order, every measure matched counts alone (80
  rounds); short connections sent back to back next to a hot one saw a p50 2 µs higher (73
  against 71 µs, 3%) and about 2% fewer requests per second, which is why it is off by
  default. The accepting listener reads each worker thread's CPU time from the kernel at
  most every 5 ms; nothing is added to the workers' loops, and with the option off nothing
  changes. Linux only; elsewhere counts decide
  ([#180](https://github.com/giong-run/Giong/pull/180)).

### Changed

- **giong**: a worker reuses the buffer that wake-ups and closures from other threads are
  queued in, instead of taking it and leaving an empty one that the next push allocates
  again. A ping-pong between tasks on two workers goes from two allocations per round trip
  to none (`bench/results/injector-reuse/`).
- **giong**: on io_uring, a busy worker's event loop no longer calls into the driver to poll
  the ring between batches of tasks when the ring has nothing to submit or reap and the
  kernel has no task work waiting; the test is inlined into the loop. Spawning and awaiting
  a task takes 5.5% fewer instructions, `yield_now` 8.4% and a round trip between two tasks
  over channels 4.1%; I/O cases and epoll are unchanged (`bench/results/park-poll/`).

### Fixed

- **giong**: on Linux, a blocking-lane thread started by a compute-lane closure (through
  `Handle::spawn_blocking`, while every blocking thread was busy) inherited the compute
  lane's nice +10 and kept it for every blocking closure it ran after, for as long as it
  lived. A blocking-lane thread now takes the nice value of the thread that built the
  runtime, as the workers have; where the process may not raise a thread's priority
  (no `CAP_SYS_NICE`), it serves the closures queued and then ends instead of waiting for
  more. The same holds for `Handle::spawn_blocking` from any thread that lowered its own
  priority.
- **giong**: a child process started with `process::Command` no longer runs on the one CPU
  of the pinned worker that started it. A Linux child inherits the CPUs of the thread that
  starts it, so every program a service ran took turns with that worker on its CPU, and
  saw one CPU (`nproc` said 1) when it sized its own threads: a child shell running four
  CPU-bound loops took 1.94-2.08 s with workers pinned (the default) against 0.53-0.56 s
  without pinning. The child now starts on every CPU the process could use before the
  workers were pinned, and the worker goes back to its own CPU right after: three system
  calls next to the spawn's own, none when no worker was ever pinned
  ([#652](https://github.com/giong-run/Giong/issues/652)).
- **giong**: `spawn_blocking` jobs, file operations on epoll and giong's other own threads
  (the accept, UDP, signal and recording threads) no longer run on the one CPU of the
  pinned worker that started them. A thread inherits the CPUs of the thread that starts it,
  and with workers pinned (the default) these took turns with that worker: 20 CPU-heavy
  jobs of about 72 ms handed to `spawn_blocking` by a busy worker took 2.88-2.97 s instead of
  about 1.45 s, and the worker got through 48-50% of its own work; now 1.43-1.51 s and
  98-102%. They now start on every CPU the process could use before the workers were
  pinned. Benchmark and raw data: `bench/helper-cpus.sh`, `bench/results/helper-cpus/`
  ([#647](https://github.com/giong-run/Giong/issues/647)).
- **giong**: a panic after a `spawn_blocking` or `spawn_compute` closure returned (its value
  dropped on the lane thread because the handle was gone, a panic payload whose destructor
  panics, a waker that panics) no longer kills the lane thread. The pool kept counting a dead
  thread as busy, so once as many had died as the lane's thread limit, every later closure
  waited forever. Lane threads now run each job under `catch_unwind`
  ([#653](https://github.com/giong-run/Giong/issues/653)).
- **giong**: a timer further away than the timer wheel's range (795 days) no longer delays
  other timers by up to 795 days. A "no limit" timeout (`Duration::MAX`, kept as a century)
  is such a timer. It waits in the wheel's top-level slot (12.4 days wide) of the time it was
  armed, and the wheel's search for the next slot to run started at that slot. So it hid the
  next top-level slot. While one was armed, a timer due more than 12.4 days ahead, or one
  crossing the next 12.4-day mark of the runtime's life (a `sleep` loop, a request timeout, an
  idle timeout), fired a whole wheel rotation late. A 3,650-day simulated soak with benign
  faults failed at day 795 on this, and now passes.
- **giong**: `release_free_memory` waits at most 60 s between two `malloc_trim` calls of the
  process. The wait was a thousand times as long as the last trim took, so a thread stalled
  during one (a CPU quota running out, a busy host) could hold off the next for minutes,
  while every server with parked connections asked again each second. It also ignores a
  wait set on a clock that started again: giong-sim starts every run of a process at the
  same virtual time, and after the first hostile soak seed every later one in the same
  process was refused all releases and ran 14 times slower (97.6 s instead of 6.6 s for 521
  simulated days); three seeds in one process now take 6.8, 6.9 and 7.0 s.

### Security

- **giong** (`unstable-grants`): a `spawn_blocking` or `spawn_compute` closure started inside
  a granted scope now runs under that grant, so a task it starts through a `Handle`
  (`spawn_on`, `spawn_balanced`) inherits the grant. Before, such a task ran with no grant at
  all: `spawn_blocking(move || handle.spawn_on(0, || connect(anywhere)))` escaped a grant
  that refused the same connect made directly or through `giong::spawn`
  ([#654](https://github.com/giong-run/Giong/issues/654)).

## [1.6.6] - 2026-12-01

Fewer system calls on epoll. A TCP stream on the epoll driver no longer calls `recv` once
more to learn that its socket is empty, so a request/response exchange makes a quarter fewer
system calls (`tcp-echo` went from 8.0 to 6.0 per round trip) and 201,000 round trips on one
core take 1,110 ms instead of 1,282 ms. `giong::observe::install_panic_hook`, off unless
called, leaves symbolizing a panic's backtrace to a thread of its own: with the standard hook
the first panicking giong-http handler held up every request on its worker for 72-90 ms, and
with this one its `500` comes back in 0.2-0.4 ms. Over HTTP/3, a full budget for unsent
answers wakes one waiting handler at a time (about 75 wake-ups in vain instead of 703), and on
Windows a stream dropped right after a dropped write ends with a FIN instead of a reset. One
function is added; no API is removed or changed.

### Added

- **giong**: `giong::observe::install_panic_hook`, off unless called: a panic on a worker
  writes its first lines at once and leaves symbolizing its backtrace (with `RUST_BACKTRACE`
  set) to a thread of its own, so the worker's other tasks are not held up. With the standard
  hook, the first panicking giong-http handler held up every request on its worker for
  72-90 ms (102-135 ms with debug info), and each later one for about 2 ms with debug info;
  with this hook the `500` comes back in 0.2-0.4 ms and the other requests stay within the
  no-panic noise. Panics off the workers still go to the hook installed before. Benchmark
  and raw data: `bench/panic-hook.sh`, `bench/results/panic-hook/`
  ([#262](https://github.com/giong-run/Giong/issues/262)).

### Changed

- **giong**: `docs/DEPLOYMENT.md` and `Builder::raise_open_files_limit` show how to give
  only the children that use `select(2)` the soft open-files limit the process started with,
  and why giong does not do it for every child: a `pre_exec` turns each spawn into a `fork`,
  37.6 ms instead of 1.9 ms from a 1 GB parent
  ([#372](https://github.com/giong-run/Giong/issues/372)).
- **giong**: on the epoll driver, a TCP stream whose last receive came back short, or found
  nothing, waits for the next "readable" event instead of calling `recv` once more to learn
  that the socket is empty. A request/response exchange makes a quarter fewer system calls:
  `tcp-echo` went from 8.0 to 6.0 per round trip (`recv` from 4 to 2), and 201,000 round
  trips on one core took 1,110 ms instead of 1,282 ms (medians of 6 runs). A stream that has
  had urgent data, or whose end or an error was reported, is never taken for empty, and
  neither is a socket with kernel TLS (giong-tls), whose receives stop at each record. Unix
  streams (a receive stops short of a message that carries descriptors), datagram sockets,
  kqueue, the completion port and io_uring are unchanged
  ([#291](https://github.com/giong-run/Giong/issues/291)).

### Fixed

- **giong-cli**: `giong test` counts a test binary's results even when a process a test left
  running writes a line in the middle of libtest's summary line ("test result: ", then the
  other line, then "ok. 2 passed; ..."). It reported 0 passed for that binary
  ([#662](https://github.com/giong-run/Giong/issues/662)).
- **giong-http**: over HTTP/3, bytes leaving a connection whose budget for unsent answers is
  full wake one waiting handler at a time, and each one that gets through wakes the next,
  instead of waking every waiting handler each time; 40 waiting handlers were woken in vain
  703 times before and about 75 now. The docs of `Server::max_concurrent_streams` and
  `docs/BEST_PRACTICES.md` say that a handler waiting on the budget keeps a taken pool
  connection or a lock it holds
  ([#282](https://github.com/giong-run/Giong/issues/282)).
- **giong**: on Windows, a stream dropped right after a write was dropped mid-send now ends
  with a FIN, as on Unix, instead of resetting the connection: its close waits up to 10 s for
  the send left running in the kernel, then resets a peer that is still not reading
  ([#587](https://github.com/giong-run/Giong/issues/587)).

## [1.6.5] - 2026-12-01

Idle connections park. An idle HTTP/1.1 keep-alive connection of giong-http's
`Server::serve` now gives up its task after `Server::park_idle_after` (default 1 s) and keeps
only its socket, its place under `max_connections` and its idle deadline, so 10,000 idle
connections of `bench/giong-web` take 184 bytes each on io_uring instead of 1,214 (240
instead of 1,221 on epoll), less than Bun's 0.28 KiB in the same benchmark; the request path
runs the same number of instructions. After a burst of tasks ends, a worker gives the memory
it left behind back to the system (with glibc through `malloc_trim`, which the process calls
for at most a thousandth of its time). No API is removed or changed.

### Added

- **giong-http** (memory): idle HTTP/1.1 keep-alive connections of `Server::serve` park.
  After `Server::park_idle_after` (default 1 s) without a request, a connection gives up its
  task: only its socket, still watched for the next request, its place under
  `max_connections` and its idle deadline are kept, and a new task serves it again when the
  client sends its next request or closes. With `bench/giong-web` on one worker, 10,000 idle
  connections take 184 bytes each on io_uring instead of 1,214 (5.5 MiB instead of
  15.3 MiB in all) and 240 bytes on epoll instead of 1,221: less than Bun 1.4.5's 0.28 KiB
  per idle connection measured in `bench/results/vs-stacks`. The idle timeout, the shutdown
  and `max_connections` work as before. A connection that sends a request at least once per
  `park_idle_after` never parks, and the request path costs no instructions more
  (`bench/instr`'s `http1` row is unchanged). TLS, HTTP/2 and Unix socket connections do not
  park; `park_idle_after` at least `idle_timeout`, or zero, turns parking off, as does an
  `idle_timeout` of 24 days or more. Method and raw data: `bench/results/idle-park/`.

### Changed

- **giong** (memory): after a burst of tasks ends, a worker gives the memory those tasks
  left behind back to the system: its spare task wakers and free task blocks, then, with
  glibc, the allocator's free pages (`malloc_trim`). It does so when a trim shrinks the task
  table, and the trims of the task and timer tables no longer wait for many sleeps of an
  idle worker (at most one hurried trim per second, before a sleep of 100 ms or more or one
  with no timer). `malloc_trim` holds the allocator's locks while it walks the free memory
  (11 ms for 100 MiB of fragmented heap, 33 ms for 300 MiB, 74 ms for 600 MiB), so the
  process calls it at most once a second, and after each call waits 1,000 times as long as
  it took: the trims take at most a thousandth of the time. Before, glibc kept the freed
  memory of thousands of task blocks resident for good, because longer-lived allocations sat
  between them.
- **giong** (memory): under epoll and kqueue, a stream's reading task waits without an
  allocation of its own (64 bytes per connection before), and a new reader replaces the
  waker of the one before rather than joining it.

## [1.6.4] - 2026-11-30

Adaptive receive, record and replay, and PostgreSQL notifications. On io_uring, a saturated
worker now arms stream receives single-shot, as its readers ask: in the benchmark lab's 1-core
row a worker serves 12% more requests per second than 1.6.1 at 11% less CPU per request, with a
21% lower median latency, and a saturated worker's peak memory grows by up to 2 MiB (+1.6 MiB
measured with 256 connections). The new `unstable-record` feature (off by default; without it
nothing is compiled) records what each worker sees (the order it polls its tasks, every I/O
result with its bytes, every clock read) and replays one worker's recording exactly, so a
failure seen once runs again, exactly, as often as needed (Linux and macOS). giong-postgres
gains `LISTEN`/`NOTIFY` behind its new `listen` feature, with a listener that opens its
connection again by itself and says when notifications may have been missed, and
`Transaction::commit_after`, which sends a last statement and the `COMMIT` in one round trip.
New error codes cover giong-durable, the durable workflows crate now in the workspace but not
published. No API is removed or changed.

### Added

- **giong**: error codes `GIONG-E0700` to `GIONG-E0707` (`Code::DurableJournal`,
  `DurableDivergence`, `DurableDecode`, `DurableStep`, `DurableAlreadyStarted`,
  `DurableConflict`, `DurableRequest`), each with its page under `docs/errors/`, for
  giong-durable, the durable workflows crate now in the workspace (not published yet)
  ([#574](https://github.com/giong-run/Giong/pull/574)).
- **giong-postgres**: `Transaction::commit_after(sql, params)` runs one last statement and
  commits, sending both in one round trip, for a record that must commit with the rest of
  the transaction (an outbox row, a journal entry)
  ([#574](https://github.com/giong-run/Giong/pull/574)).
- **giong-postgres**: `LISTEN`/`NOTIFY`, with the new `listen` feature (off by default; without
  it nothing of it is compiled). `Pool::listen(channel)` opens a connection of its own,
  outside the pool's connections, and returns a `Listener`: `recv()` returns the next
  `Notification` (`channel()`, `payload()`, `process_id()`), `listen()` and `unlisten()`
  change its channels. When the connection closes, `recv` opens a new one, listens to the
  same channels and returns the new `ErrorKind::NotificationsMissed` (`GIONG-E3012`) so the
  caller reads its state again; the same error reports notifications thrown away when more
  than `Config::max_result_size` bytes of them waited. Channel names that PostgreSQL would
  change are refused before sending (`GIONG-E3011`).
- **giong**: `error::Code::PostgresNotificationsMissed` (`GIONG-E3012`).
- **giong**: record and replay, behind the new `unstable-record` feature (off by default; without
  it nothing is compiled and the runtime is unchanged). `Builder::record(dir)`, or
  `GIONG_RECORD=dir` with no code change, makes each worker write what it sees to
  `dir/worker-N.giongrec`: the order it polls its tasks, every I/O result with the bytes the
  kernel wrote for it, and every clock read giong's timers and deadlines make, on io_uring and
  epoll alike. `Builder::replay(file)`, or `GIONG_REPLAY=file`, runs the same program against
  one worker's recording instead of the kernel, exactly as recorded, so a failure seen once
  becomes a run that repeats on any machine; the first request that differs stops it with
  `GIONG-E0042`, and the end of a recording (where a crashed process stopped) with
  `GIONG-E0044`. `record::Recording` reads, dumps and compares recordings. Replay covers what a
  worker does on its own; work sent from another thread stops it with `GIONG-E0043`. New codes
  `GIONG-E0040` to `GIONG-E0044`.

### Changed

- **giong** (performance): on io_uring, a saturated worker arms stream receives single-shot,
  as its readers ask, instead of keeping one multishot receive per connection. On a
  saturated worker the data is already in the socket when the reader asks, and a single-shot
  receive then completes as it is submitted, without the multishot receive's wake-up, task
  work and retry. The worker switches after a run of turns that each brought 16 or more
  receive completions with data waiting, stays single-shot only while nearly all of them
  complete as submitted, and switches back when it keeps up again. In the benchmark lab's
  1-core row (64 connections, closed loop) a worker serves 12% more requests per second than
  1.6.1 (152,387 against 135,610) at 11% less CPU per request (6.5 µs against 7.3), with a
  21% lower median latency; the other rows stay within their noise. A saturated worker's
  peak memory grows by at most one page per pool buffer (up to 2 MiB with the default 512
  buffers; 0.7 MiB in the 1-core row). `GIONG_RECV_MODE=multishot` or `single` fixes the
  mode. Method and raw data: `bench/results/adaptive-recv/`.

## [1.6.3] - 2026-11-30

Receive bundles, and a leaner HTTP stack. The new `Builder::recv_bundles(true)` (off by
default; io_uring on Linux 6.18 and newer with packed buffers) lets a stream receive take
several pool buffers in one completion: one worker receiving 8 bulk streams moved 2.9 times as
many bytes per second with 61% less CPU per GiB, 64 streams 2.4 times with 51% less, and one
stream stayed level. Small messages pay for it (a TCP echo runs about 6% more instructions per
round trip, an HTTP/1 request 3% more), so it is meant for services that receive in bulk.
giong-http scans request and response heads eight bytes at a time: a browser's request (15
headers, 767 bytes) takes a third fewer instructions to serve, and the client's HTTP/1.1
requests 6% fewer. HTTP/2 connections wait for their deadlines on one alarm (3.0% fewer
instructions per request and response, 88 bytes less per idle connection) and find their fixed
header names when giong-http is compiled (about 2% fewer). The client remembers the route of
its last request and parses URLs in one pass: its HTTP/1.1 requests take 3.8% fewer
instructions, HTTPS 2.5% and HTTP/2 2.4%. Every head, header block and URL comes out the same
as before. No API is removed or changed.

### Added

- **giong**: `Builder::recv_bundles(true)` lets a stream receive take several pool buffers in
  one completion (`IoUringFeature::RecvBundles`, io_uring on Linux 6.18 and newer with packed
  buffers). A stream that brings more than one buffer's worth at a time then costs one pass
  through the socket and one completion instead of one per buffer; `recv` still hands out one
  buffer at a time, and `recv_into` stops the bundle so that a large body still goes straight
  into its own buffer. One worker receiving 8 bulk streams moved 2.9 times as many bytes per
  second with 61% less CPU per GiB, 64 streams 2.4 times with 51% less; one stream stayed
  level, and HTTP uploads of 16 and 64 KiB came within 2% (inside the spread of the runs). The
  cost is on small messages: a TCP echo runs about 6% more instructions per round trip and an
  HTTP/1 request 3% more, so it is off by default and meant for services that receive in bulk.
  Other kernels, drivers and systems ignore it, and `GIONG_IO_URING_OFF=recv-bundles` turns it
  off again. Method and raw data: `bench/pipelines`, `bench/results/pipelines-bundles/`.

### Changed

- **giong-http**: the client remembers the route of its last request (comparing it costs a
  tenth of hashing it), times its idle connections by the worker's clock of the turn instead
  of a clock read per request, and reads a URL's authority and host in one pass each.
  HTTP/1.1 requests from the client take 3.8% fewer instructions, HTTPS 2.5% and HTTP/2
  2.4%; every URL parses to the same answer as before (`bench/results/client-request/`).
- **giong-http**: an HTTP/2 connection, served or opened by the client, waits for its
  deadlines (and, served, for the shutdown) on one alarm armed from one wait to the next,
  instead of a timer taken out of the wheel and put back whenever its deadline moved
  (twice a request) and a separate shutdown registration. An HTTP/2 request and response
  take 3.0% fewer instructions, and an idle HTTP/2 connection keeps 88 bytes less (−3.7%)
  (`bench/results/h2-alarm/`).
- **giong-http**: request and response heads are scanned eight bytes at a time: the search
  for the end of a head, the colon after each field name and the check of each field value
  (HTTP/1.1, and the field values of HTTP/2 and HTTP/3). A browser's request (15 headers,
  767 bytes) takes a third fewer instructions to serve, the client's HTTP/1.1 requests 6%
  fewer; the verdict on every head is the same (`bench/results/header-scan/`).
- **giong-http**: the HTTP/2 header encoder finds the fixed names of every request and
  response (`:method`, `:scheme`, `:authority`, `:path`, `:status`, `date`,
  `content-length`) in the static table when giong-http is compiled instead of looking them
  up per field, and writes one-byte integers without a call. An HTTP/2 request and response
  take about 2% fewer instructions; the blocks are the same bytes as before
  (`bench/results/hpack-encode/`).

## [1.6.2] - 2026-11-29

A QPACK security fix, zero-copy sends for QUIC and proxies, and per-request arenas. With a
QPACK dynamic table (`qpack_table_size`, off by default), an encoder-stream instruction that
arrives in pieces is decoded only once it is whole: a peer that sent it a byte at a time held a
worker for about 15 s of CPU per 98 KB sent with a 64 KiB table, and 1.1 ms now. giong-quic's
new `SendStream::write_chunk` sends owned `Bytes` without copying them: with 4 connections of
16 MiB, the server spends 24% less CPU per KiB than with `write_all` (970 ns instead of 1,273;
quinn 1,109) and sends 8.35 Gbit/s (quinn 7.33). One connection is still 5% slower than quinn
(6.87 against 7.25 Gbit/s, ranges overlapping). The new `TcpStream::splice_to` and
`UnixStream::splice_to` move bytes between streams through a pipe on Linux, so they never
enter the program: a one-worker proxy moving 8 streams spent 23% less CPU per GiB than a
`read` and `write_all` loop and moved 30% more per second; calls of 4 KiB or less cost the same
as the loop.

The new `allocator-api` feature (off by default, Rust 1.100) adds `giong::arena::Arena`, a
per-request bump arena, and `query_in` in giong-postgres and giong-mysql, which puts a query's
rows in it: 3 allocations fewer per query and 2.5% fewer instructions with glibc's malloc (0.2%
with a cheap allocator), and no smaller memory. The future of `TcpStream::connect` by name is
about 20 times smaller (5,624 to 288 bytes), with the same instructions per connect. The
HTTP/2 frame code is proven against Vest-generated formats to round-trip and never panic or
read past a slice, with byte-identical machine code. A worker now reads the clock once when it
wakes and fires its timers by that reading: HTTP/1.1 requests take about 5% fewer instructions,
giong-web routes 3.5% and giong-redis commands 7%, with every timer firing when it did before.
Capability grants arrive behind the new `unstable-grants` feature (off by default and compiled
out without it): `Scope::grant` limits which hosts, addresses, directories, programs and
secrets a task and its children may reach, refusing with `GIONG-E0053` and `GIONG-E0054`, for
112 to 286 more instructions per checked connect or open inside a grant, and none without the
feature. No API is removed or changed.

### Added

- **giong**: the `allocator-api` feature (Rust 1.100, the first release with a stable
  `Allocator` trait; off by default, and the rest of giong stays on Rust 1.80):
  `giong::arena::Arena`, memory for one request that implements `Allocator`
  (`Vec::new_in(arena.clone())`, `Box::new_in`). It serves allocations by moving a pointer
  forward in blocks that the worker reuses (a thread keeps up to 64 free 4 KiB first
  blocks), reuses the room of the last allocation freed (a growing `Vec` grows in place),
  and gives everything back at once when the last clone is dropped.
- **giong-postgres**, **giong-mysql**: with `allocator-api`, `Client::query_in(sql, params,
  &arena)` and `Pool::query_in`: `query` with the rows' values and the list of rows in an
  arena (`Vec<Row, Arena>`, the same `Row`), three of the client's five allocations per
  statement fewer. Against bench/instr's fake servers with glibc's malloc, instructions per
  query -2.5% (io_uring) and -1.8% (epoll) for PostgreSQL, -2.7% and -1.7% for MySQL; with
  the instr gate's fixed-cost allocator, -0.15% to -0.23% (`bench/arena.py`, results in
  `bench/results/arena/`). Built without the feature, nothing changes.
- **giong**: capability grants on task scopes, behind the unstable `unstable-grants` feature
  (off by default, compiled out without it). `Scope::grant(Grant)` limits what a task and
  everything it spawns may reach: hosts and ports by name (checked before the DNS query, and a
  granted name that resolves to a loopback, link-local or metadata address is refused), address
  ranges, Unix sockets, listening ports, directories (opens on Linux go through `openat2`
  `RESOLVE_BENEATH`, so a symlink cannot leave the directory), programs, and secrets that are
  only revealed to the destination they are bound to. An inner grant only narrows. A refusal is
  `GIONG-E0053` (`GIONG-E0054` for a secret), journaled in `giong::grant::decisions()`; audit
  mode refuses nothing and logs what it would refuse; `grant::live()`, `Grant::rules()` and
  `grant::recent_decisions()` show what is in force. Design: `docs/design/capability-grants.md`.
  Cost inside a grant (callgrind): +112 instructions per connect by address, +212 per connect
  by name, +286 per file open (no difference in wall time: 1,110 ns against 1,081 ns, median
  of 15 runs), +177 per spawn; none without the feature, within 0.70% on every
  `scripts/instr.py` row with it and no grant.
- **giong-tls, giong-postgres, giong-mysql, giong-redis, giong-http, giong-mcp**: an
  `unstable-grants` feature each (off by default). A `TlsStream` says where it goes
  (`giong::grant::Destination`) when its TLS name is the host its TCP connection was made to;
  `Config::password_secret` takes a database password as a grant's secret, and the HTTP
  client's `RequestBuilder::header_secret` a header value, each revealed only to the server
  the secret is bound to (`GIONG-E0054` otherwise; a `Host` header naming another host is
  refused). giong-mcp's `grants` tool lists the grants alive, their rules and counts, and the
  latest refusals.
- **giong-quic**: `SendStream::write_chunk(Bytes)` sends owned bytes without copying them:
  the stream keeps the `Bytes` (a reference count) until the peer has acknowledged them,
  where `write_all(&[u8])` copies every byte into the stream first. Serving 16 MiB answers
  on one worker it takes 24% less server CPU per KiB than `write_all` and 13% less than
  quinn's own `write_chunk` (970 against 1,273 and 1,109 ns/KiB, 8.3 against 7.3 Gbit/s
  for quinn); data in `bench/results/quic-write-chunk/`.
- **giong**: `TcpStream::splice_to` and `UnixStream::splice_to` move bytes from one stream
  to another until the source ends or a limit is reached, what a proxy does with a body or
  a tunnel. On Linux the bytes never enter the program: each step is a non-blocking
  `splice(2)` through a pipe, made when the socket is ready, on io_uring and on epoll alike
  (io_uring's own splice would hold a blocking kernel thread per waiting connection). A
  one-worker proxy moving 8 streams spent 23% less CPU per GiB than a `read` and
  `write_all` loop and 20% less than one with `recv_into`, and moved 30% more per second;
  forwarded bodies of 64 KiB and 1 MiB cost 32% less CPU each, 16 KiB ones 11% less, and
  calls of 4 KiB or less copy through a buffer, so they cost the same as the loop. It may
  follow `recv` on the same stream (what `recv` already took in goes first, and a limit
  inside it leaves the rest to the next `recv`). Each worker keeps up to 4 empty pipes for
  later calls; pipes that carry a stream are enlarged to 1 MiB within a quarter of the
  user's pipe pages (`fs.pipe-user-pages-soft`), so a busy proxy never shrinks the pipes of
  other programs. On macOS and Windows the same call copies through one 64 KiB buffer. No
  new error code, and no change for code that does not call it. Method and raw data:
  `bench/pipelines`, `bench/results/pipelines-splice/`.
- **giong-http**: the HTTP/2 frame code is proven to read and write exactly the frame
  formats of `verify/h2_frame.vest`, whose parsers and serializers
  [Vest](https://github.com/secure-foundations/vest) generates with Verus proofs that they
  round-trip and cannot be fooled by a second encoding: a frame header Gióng writes reads
  back the same, two headers it reads as the same differ at most in the reserved bit, and
  nothing in the frame layer panics or reads past a slice. The shipped code is unchanged
  (byte-identical machine code), with no new dependency; `docs/verus.md` has what is proven
  and the measurements behind keeping Gióng's own code rather than Vest's.

### Changed

- **giong**: a worker reads the clock once when it wakes up, and its timers fire by that
  reading in nanoseconds instead of a second read converted from an `Instant`; a turn that
  ends in the millisecond of the last check skips the timer wheel. HTTP/1.1 requests take
  about 5% fewer instructions, giong-web routes 3.5% and giong-redis commands 7%, with
  every timer firing at the same time as before
  (`bench/results/turn-clock/`).
- **giong**: the future of `Resolver::lookup_ip`, `lookup_host` and `TcpStream::connect` by name
  is about 20 times smaller (connect: 5,624 to 288 bytes, lookup: 5,328 to 136): the DNS
  queries' state is boxed, and only when a lookup goes to the network. A task that connects by
  name no longer carries 5 KB it rarely uses, and no longer copies it each time it is made;
  instructions per connect are unchanged (6,872 and 6,868, callgrind).

### Security

- **giong-http**: with a QPACK dynamic table (`Server::qpack_table_size` or
  `ClientBuilder::qpack_table_size`, off by default), an encoder-stream instruction that
  arrives in pieces is decoded only once it is whole. Each piece made the decoder read the
  instruction again from its start, copying and Huffman-decoding its first string each time,
  so a peer that sent a long first string and then the rest a byte at a time held a worker for
  as long as it liked: with a 64 KiB table, about 15 s of CPU for 98 KB sent (1.1 ms now), and
  1 s for 26 KB with a 16 KiB table (0.2 ms now).

## [1.6.1] - 2026-11-29

Cheaper spawns and three QUIC fixes. A spawned task's memory now comes from blocks the worker
reuses, so a spawn in a burst of 64 tasks takes 27% fewer instructions (590 instead of 804)
with the system allocator. In giong-quic, `Connection::flushed` is right with early data, and
`SendStream::acknowledged` after a reset no longer waits for the idle timeout.

### Changed

- **giong** (performance): a spawned task's memory comes from blocks the worker reuses
  instead of a `malloc` and a `free` per spawn. glibc keeps seven free blocks of a size per
  thread, so a burst of spawns fell to its slow path, which cost more than a quarter of the
  spawn. With the system allocator, a spawn in a burst of 64 tasks takes 27% fewer
  instructions (590 instead of 804) and 18% less time (66 ns instead of 80), in a burst of
  1,024 28% fewer and 19% less, and a single spawn and await 7% fewer and 8% less. Each
  task is also 8 bytes smaller (no weak count). The cache is bounded: at most 256 KiB of
  free blocks per size and 512 KiB in all per thread, and a task larger than 256 KiB is
  not kept. No API change. Method and raw data: `bench/results/task-blocks/`.

### Fixed

- **giong-quic**: `SendStream::acknowledged` after `SendStream::reset` returns once the peer has
  acknowledged the reset, as documented now. quinn-proto gives no event for that
  acknowledgement, so the call waited until something else woke it, in a test until the
  connection's idle timeout 30 s later.
- **giong-quic**: `Connection::flushed` is right with early data. On a server, streams the client
  opened in 0-RTT data and not accepted yet made it wait until it gave up (`write_timeout` in an
  HTTP/3 shutdown). On a client whose early data the server refused, the streams opened in it
  were still counted, so it could return before the peer had the streams opened after: half a
  megabyte finished after the refusal was lost in a test when the connection closed after
  `flushed`.

## [1.6.0] - 2026-11-29

HTTP/3 is stable, and work can now be bounded in time and in what it may touch. giong-http's
HTTP/3 keeps its API for the rest of 1.x under the `http3` feature (`unstable-http3` stays
as an alias), and giong-quic joins the stability promise with a configuration that needs no
rustls types. HTTP/3 gains what a server in production needs: responses scheduled by RFC
9218 priorities (on a link carrying four 1 MiB responses, a fifth asked for with `priority:
u=0` arrives in 157 ms instead of 655 ms, −76%, for 73 instructions per request); a QPACK
dynamic table, off by default (with aioquic, 90.5% fewer bytes for 50 requests carrying a
cookie and 92.6% fewer for 100 response heads); a shutdown in two steps that no longer
refuses the requests already on their way; streamed request bodies in the client; and Happy
Eyeballs, so `https://localhost` no longer waits 5 s on Windows. CI checks it against Chrome
and aioquic, each way. `giong::task` brings structured concurrency: scopes whose children
cannot outlive them, and deadlines that io_uring carries into the kernel as linked timeouts,
so a cut read leaves late data in the socket (two-hour soaks: 135.8 million connections per
driver, 13.6 million reads cut by a deadline, every checked late reply intact); code that
uses none of it costs at most 0.3% more instructions. `Builder::sandbox` limits each
worker's io_uring to the operations giong submits, instead of turning io_uring off as
container runtimes do, and refuses file access by path unless allowed; it is off by default
and then costs at most 0.062% more instructions. giong-quic's driver is faster (a stream
round trip takes 7.4% fewer instructions and a request under load 21% fewer syscalls, both
now below quinn's), an HTTP/1.1 request under load costs 3.8% fewer instructions, and on
Windows a worker no longer stalls while a written file closes (longest stall 18-100 ms
instead of 295-1192 ms). On musl, `fs::OpenOptions::custom_flags` now keeps `O_PATH`, and
giong-quic's `Endpoint::connect` no longer fails a connection whose handshake finished when
the server closed it at once. Losses, stated: quinn's zero-copy path still sends a bulk
transfer with 21% less CPU; writing a new file on Windows is slower (64 MiB in 60 ms instead
of 22 ms); an idle HTTP/3 connection closes up to `shutdown_linger` later in a shutdown.
giong-quic's `ServerConfig::new` and `ClientConfig::new` now need its `unstable-rustls`
feature; no other stable API is removed or changed.

### Added

- **giong-quic**: `Connection::flushed` waits until the peer has acknowledged every stream this
  side finished or reset, and `SendStream::acknowledged` until it has acknowledged one finished
  stream. Closing a connection drops what is still unsent or unacknowledged on its streams, so a
  side that closes after its last writes waits for one of these first.
- **giong-quic**: `SendStream::stopped` waits for the peer to ask for no more data
  (`STOP_SENDING`) and gives its code, so a sender with nothing to write yet learns it without
  writing.
- **giong-http**: the HTTP/3 client sends streamed request bodies (`RequestBuilder::streamed_body`)
  with their trailer fields, full duplex: the response is read while the body is still being
  written, and what is left of the body after the response head goes out from a task of its own.
  A body the producer aborts resets the stream with `H3_REQUEST_CANCELLED`; a server that answers
  without reading (STOP_SENDING with `H3_NO_ERROR`) gets no more of it and the producer is told;
  a request rejected before anything of its body was taken is sent again. A response given up
  before it ends (dropped, or the request timed out) cancels the rest of the body too. Such requests used to
  be refused with prior knowledge and sent over TCP otherwise.
- **giong-http**: `Server::serve_h3` schedules responses by RFC 9218 priorities: the urgency of
  a request's `priority` header field, a PRIORITY_UPDATE frame from the client (buffered for up
  to 64 requests not read yet), or the response's own `priority` field when the handler sets
  one. More urgent responses are sent first; responses of equal urgency share the connection in
  turn, so the incremental flag is accepted and not used. PRIORITY_UPDATE on a request stream,
  or for a stream that is not a request stream, is the connection error RFC 9218 names. The
  server's control stream goes ahead of every response. On a connection carrying four 1 MiB
  responses over an 8 MB/s path, a fifth 1 MiB response asked for with `priority: u=0` arrives in
  157 ms instead of 655 ms (−76%); the four others end 0.6% later. Cost: 73 instructions per
  request (+0.12%). See `bench/results/h3-priorities/`.
- **giong-quic**: `SendStream::set_priority` and `Connection::set_priority` (by stream ID): of
  the streams with data to send, those with the highest priority go first.
- **giong-http**: `Server::qpack_table_size` (feature `http3`) allows HTTP/3 clients a
  QPACK dynamic table (RFC 9204), off by default. A client then sends a field it repeats (a
  cookie, its `user-agent`, the `:authority`) once and refers to it after: with aioquic's
  encoder, 50 requests carrying a 200-byte cookie took 1,168 bytes of field sections and encoder
  stream instead of 12,350 (−90.5%), and the server spent 13% fewer instructions per request. A
  connection holds at most the configured bytes of table, at most 16 requests may wait for
  insertions, a request that gives up waiting is cancelled for the client's encoder, and a
  client that leaves more than 16 KiB of acknowledgments unread has its connection closed
  (`H3_EXCESSIVE_LOAD`).
  Responses still use the static table alone.
- **giong-http**: `ClientBuilder::qpack_table_size` (feature `http3`) does the same for
  responses: an HTTP/3 server may fill a dynamic table of that size, off by default. Against an
  aioquic server repeating `server`, `cache-control`, a 150-byte `set-cookie` and more, 100
  response heads took 1,737 bytes instead of 23,391 (−92.6%), and the client spent 12% fewer
  instructions per request. Requests still use the static table alone.
- **giong-http**: the `h3_get` example, an HTTP/3 client for trying other servers.
- **giong-http**: HTTP/3 is stable: the `http3` feature (`Server::serve_h3`, and with `client`
  the client's `http3` and `http3_prior_knowledge`) keeps its API for the rest of 1.x, as the
  rest of giong-http does. `unstable-http3`, its name before, stays as an alias.
- **giong-quic**: joins the stability promise, with a configuration that needs no rustls types:
  `ServerConfig::from_pem` and `with_single_cert`, `ClientConfig::with_root_pem` and
  `with_roots`, and `alpn` on both. The re-exported `CertificateDer` and `PrivateKeyDer` come
  from rustls-pki-types, which stays at 1.x.
- **giong-tls**: `system_roots()`, the certificate authorities `TlsConnector::with_system_roots`
  trusts, for other clients such as giong-quic's (`ClientConfig::with_roots`).
- **giong**: `Builder::sandbox` and the `giong::sandbox` module, a sandbox that keeps io_uring.
  Seccomp cannot see io_uring's operations, which is why container runtimes block io_uring
  outright; giong restricts io_uring itself instead. Each worker's ring is created disabled,
  limited to the operations giong submits (`IORING_REGISTER_RESTRICTIONS`), then enabled; on
  Linux 7.0 every ring a covered thread creates later is limited the same way (per-task
  restrictions, with `no_new_privs` set), and `FileAccess::ReadOnly` adds classic BPF filters
  that refuse opens for writing in the kernel. Operations by path (`giong::fs`) are allowed as
  far as `Sandbox::files(FileAccess)` says, `None` by default, and refused otherwise with
  `GIONG-E0051` before the kernel is asked; the network and operations on open descriptors are
  untouched. `Sandbox::require` fails start with `GIONG-E0050` where a layer is missing (it
  needs Linux 7.0 for now), `Sandbox::best_effort` applies what the kernel has and says what it
  could not, and `Sandbox::audit` refuses nothing and logs each operation it would refuse once,
  as a JSON line. `giong::sandbox::report()` tells what a worker got; `GIONG_SANDBOX=none|
  read-only|read-write` gives a best-effort sandbox to a runtime that has none. Off by default:
  without it no operation pays anything. Seccomp, Landlock and dropping privileges are the next
  layers.
- **giong**: `giong::task`, structured concurrency. `Scope` runs futures that may borrow
  local data as children of one call: none outlives `Scope::run`, and the first error
  cancels the rest. `Scope::with_deadline` and `Scope::with_timeout` give a piece of work a
  deadline that everything inside it obeys: on io_uring the operations that wait on a peer
  (connect, one-off reads, waiting for a writable or readable descriptor) carry it into the
  kernel as a linked timeout, so the kernel cancels them at the deadline even while the
  worker is busy and data that arrives later stays in the socket; on the other drivers the
  scope's timer ends them. `deadline()` and `remaining()` let libraries pass the time left
  on. `TaskGroup` owns a changing set of tasks, gives results as they finish and aborts the
  rest on drop; its tasks inherit the deadline and task-local values. `task_local!` declares
  values every call inside a piece of work can read. New codes `GIONG-E0024` (deadline
  passed), `GIONG-E0025` (scope cancelled), `GIONG-E0026` (a scope run twice at once);
  `JoinError::DeadlineExceeded`; `IoUringFeature::LinkedDeadlines`
  (`GIONG_IO_URING_OFF=linked-deadlines` turns it off). Code that uses none of it runs as
  before: at most +0.3% instructions on the io_uring cases of `scripts/instr.py`, idle
  memory unchanged. `giong::spawn` and `giong::time::timeout` are unchanged.

### Changed

- **giong-http**: an HTTP/3 connection now shuts down in two steps, as RFC 9114 (section 5.2)
  recommends: a first GOAWAY that refuses nothing stops new requests, the requests the client
  sent before it heard of it are still taken for `Server::shutdown_linger` (default 100 ms, at
  least a round trip), and then the GOAWAY that names the first request refused. Before, those
  requests got `H3_REQUEST_REJECTED` and had to be retried elsewhere. The cost, stated: an idle
  HTTP/3 connection closes up to `shutdown_linger` later in a shutdown, as an idle HTTP/1.1
  connection already did. `shutdown_linger(Duration::ZERO)` keeps the single GOAWAY.
- **giong-quic**: `ServerConfig::new` and `ClientConfig::new`, which take rustls'
  configurations, need the new `unstable-rustls` feature, as `giong-tls`'s `from_rustls` do:
  rustls' types follow the rustls version giong-quic uses, which a minor release may raise.
  Code that calls them adds `features = ["unstable-rustls"]` to its giong-quic dependency, or
  moves to the constructors above.
- **giong-http** (performance): an HTTP/1.1 connection's write timeout waits on the
  connection's alarm, the one its reads wait on, instead of arming a timer of its own for
  every write that has to wait (which every write does while a busy worker batches its sends)
  and cancelling it; and `Request::method` and `Request::target` check their bytes as ASCII
  instead of UTF-8. Under load on one worker (bench/giong-http's `/json`, 32 connections) the
  server spends 3.8% fewer instructions per request: 5,381 instead of 5,593, of which timers
  175 fewer and the two text checks 52 fewer. In `bench/instr`, giong-web's router takes 3.4%
  fewer instructions per request (9,346 instead of 9,676 on io_uring), and an idle HTTP/1.1
  connection 24 bytes less (1,080 bytes on io_uring). Method and raw data:
  `bench/results/http-write-alarm/`.
- **giong-quic** (performance): an endpoint's driver sends quinn-proto's datagrams from the
  buffer they were built in, instead of copying each batch into another buffer; sends a batch
  in its own turn when the socket has room, instead of spawning a task for every batch (only
  a send that has to wait becomes a task); and waits for its connections' next deadline on
  one alarm kept armed from one wait to the next, instead of a new timer every turn. A stream
  round trip costs the server 7.4% fewer instructions (28,308 instead of 30,567; quinn 0.11
  takes 29,354), and under load a request costs 21% fewer syscalls (0.48 instead of 0.61;
  quinn 0.58). A 16 MiB answer costs 5.9% less CPU per KiB on a 4-vCPU VM; quinn's
  zero-copy `write_chunk` still sends it with 21% less. HTTP/3 in giong-http runs on it.
  Method and raw data: `bench/results/quic-send-path/`.

### Fixed

- **giong-http**: at the end of a shutdown, an HTTP/3 connection is closed only once the client
  has acknowledged the last responses, for at most `write_timeout`. It was closed as soon as the
  last handler returned, which dropped what QUIC had not sent yet: a 512 KiB response written
  during a shutdown lost most of its bytes every time in a test, and a slow macOS runner lost a
  small one ([#560](https://github.com/giong-run/Giong/issues/560)).
- **giong**: `fs::OpenOptions::custom_flags` keeps `O_PATH` on musl. The access mode bits
  were cleared with `O_ACCMODE`, which on musl also holds `O_PATH` (as `O_SEARCH`), so an
  `O_PATH` open became an ordinary read-only open there: it needed read permission and gave a
  descriptor that reads. Only `O_WRONLY` and `O_RDWR` are cleared now, on every C library.
- **giong-quic**: `Endpoint::connect` returns the connection when the handshake finished,
  even if the server closed it before the connecting task ran (a server that closes right
  after accepting). It failed with `GIONG-E3602` as if the handshake had not finished, which
  a client slowed by ThreadSanitizer hit in the test suite; the close now shows on the
  connection's first use, as `Connection::handshake` already reported it.
- **giong**: on Windows, a worker no longer stops for as long as the disk takes when a task
  closes a file it wrote to or writes past the end of a file. `CloseHandle` on a written file
  runs the file system's cleanup and the filter drivers' scans, and NTFS runs a write past
  the data already written synchronously even on an overlapped handle; both ran on the
  worker, and in CI either took up to 0.85 s, during which the worker served nothing else
  (a cross-worker job waited 5 s, [#483](https://github.com/giong-run/Giong/issues/483)).
  Both now run on a blocking thread. In a 60 s soak the longest worker stall went from
  295-1192 ms to 18-100 ms, and the soak moved 20% more datagrams. Writing a new file is
  slower: 64 MiB in 64 KiB writes took 60 ms instead of 22 ms on `windows-2022`. A write
  inside the file, and the close of a file opened only for reading, stay on the worker.
  Dropping a file that was written to now returns before the file is closed: until the
  blocking thread has closed it, Windows may refuse to rename it, remove it or its directory,
  or open it without sharing, so await `File::close` before that.
- **giong-http**: the HTTP/3 client races a host's addresses as Happy Eyeballs does (RFC 8305):
  the next address starts 250 ms after the previous one, or as soon as it fails, and the first
  connection made wins. Before, each address got its share of the connect timeout in turn, so
  `https://localhost` to a server listening on 127.0.0.1 waited 5 s on systems that resolve
  `localhost` to ::1 first (Windows), and a host with one dead address of two waited half of
  `connect_timeout` on every new connection.

## [1.5.7] - 2026-11-28

Fixes for `giong dev` and `giong cache` while they start processes, and the first
machine-checked proofs of Gióng's code. A Verus proof now shows that the `ipc` ring never
reads or writes outside its mapping, never panics and never loops for ever, whatever the
other process writes into the shared memory; it found one bug, fixed here: a hostile sender
could keep a receive, and its worker, looping with a wrap marker at the start of the ring,
which is now reported as corrupt (`GIONG-E0091`). A second proof shows that a worker never
forgets a woken task. On Linux, a child process that exits while another thread is starting
one can end a socket read with a timeout early (EINTR), and `giong dev` took that for a
failure: in its requests to the service, in the dashboard and in the web client. In a test
with three threads starting processes, 39 of 40 such reads ended early; they now read again
within their deadline. The build store no longer takes a project lock it has just let go of
for a running build (a process being started holds a copy for a moment, up to 20 ms measured
under load), while a running cargo build's lock is still reported at once. `giong cache
share` and `giong cache fill` give a project they skipped the fix for its cause. No API is
removed or changed.

### Added

- **giong**: a Verus proof that the `ipc` ring never reads or writes outside its mapping,
  never panics and never loops for ever, for every capacity and whatever the other process
  writes into the shared memory, with no bound (`docs/verus.md`). It covers the shipped
  code itself: CI checks that the proof's copy of `src/ipc/ring.rs` is token for token the
  source, and that each planted bug is rejected. Nothing changes for users: no new
  dependency, no new code in the crate ([#540](https://github.com/giong-run/Giong/pull/540)).
- **giong**: a Verus proof that a worker never forgets a task: in every execution where
  threads that can run do run, every wake-up of a live task is followed by a poll that
  sees it, for any number of tasks, waking threads and queued entries. It covers a model
  of `RunFlag`, the doorbell, the injector, the run queue and the worker's sleep; CI fails
  when a function the model describes changes until the model is checked against it
  (`docs/verus.md`) ([#540](https://github.com/giong-run/Giong/pull/540)).

### Fixed

- **giong-cli**: `giong cache share` and `giong cache fill` now give a project they skipped
  the fix for its cause. A build directory or store that could not be written was told to
  `rustup update stable` by `share`, and anything but a running build was told to check
  `cargo generate-lockfile` by `fill`. `fill` also reports a store that cannot link or write
  as a warning, as `share` does.
- **giong-cli**: on Linux, `giong dev` no longer reports a running service as unreachable, or
  drops a dashboard request, when a process it starts at that moment exits. A child that exits
  sends `SIGCHLD`, which ends a socket read with a timeout early with EINTR when another thread
  is starting a process; the requests to the service, the dashboard's request reader and the
  web client took that for a failure. They now read again within their deadline. In a test
  with 3 threads starting processes, 39 of 40 such reads were ended early
  ([#537](https://github.com/giong-run/Giong/issues/537)).
- **giong-cli**: the build store no longer takes a project's lock, just released, for a
  running build. A process that `giong dev` or `giong cache` starts from another thread holds
  the lock for a moment, until its program runs, so a first build could skip a project to
  fill from and `giong cache gc` could leave a build directory alone with no build running. A
  lock this process let go of in the last 200 ms and finds taken is now tried again until
  then; a running cargo build's lock is still reported at once
  ([#535](https://github.com/giong-run/Giong/issues/535)).
- **giong**: `ipc` receivers report a wrap marker at the start of the ring as corrupt
  (`GIONG-E0091`) instead of skipping a whole ring; a hostile sender that kept moving its
  position could otherwise keep a receive, and its worker, looping. Found by the new Verus
  proof ([#540](https://github.com/giong-run/Giong/pull/540)).

## [1.5.6] - 2026-11-28

A fast first build for new projects, and a faster HTTP server. `giong dev` starts a new
project's first build from the dependency builds your other projects already made: eight
projects from `giong new`, built one after another, took 58.7 s for their first builds and
test builds instead of 131.0 (-55%), and a second web + SQLite project 3.1 s instead of
23.6. giong-http answers an HTTP/1.1 request with 22.7% fewer server instructions (4,934
instead of 6,387 for `/json`) and no allocation. On bare metal, one worker serves 488,417
requests/s instead of 454,801 (+7.4%), and HTTP/2 over TLS 8.1% more. One loss is still
open: on one worker, giong-http serves 5.7% fewer requests than a hand-rolled Tokio loop
(518,001). Over HTTP/1.1, `min_body_rate` now credits the body bytes that arrive with the
request head, so it no longer cuts a client that sent them together and keeps the rate. No
API is removed or changed.

### Added

- **giong-cli**: a new project's first dev build takes the dependency builds your other
  projects already made. Before a dev build, `giong dev` adds them to the project's
  `target/debug`: cargo's own unit hash names each one, and cargo checks each fingerprint and
  builds again whatever differs. A unit comes only with its dependencies from the same project,
  or when the dependencies here have the same bytes. Then cargo compiles only what is left.
  Eight projects from `giong new` built one after another: first build plus first test build
  of all eight went from 131.0 s to 58.7 s (-55%). The seven after the first went from
  109.0 s to 34.7 s (-68%). A second web + SQLite project went from 23.6 s to 3.1 s.
  Edit-and-rebuild times stay the same, and release builds are always cargo's own.
  `giong cache fill` does it by hand.

### Changed

- **giong-http** (performance): a keep-alive connection's idle and request timeouts and its
  shutdown signal are one alarm in its worker's timer wheel, armed once for the connection and
  moved to each new deadline (a later deadline only changes the one its entry keeps), instead
  of a timer armed and cancelled and a shutdown waker registered and removed around every wait.
  An HTTP/1.1 request costs 6.3% fewer instructions (`bench/instr`'s `http1`: 6,971 instead of
  7,439 on io_uring; the server alone 5,123 instead of 5,566, 8.0% fewer), giong-web's router
  4.5%, the client over HTTP/1.1 2.4%, HTTPS 1.6%; no case of `bench/instr` went up. The
  connections of a worker share one copy of the server's settings instead of a copy each, so
  every idle connection takes 112 bytes less (on io_uring: HTTP/1.1 1,150 bytes, HTTP/2 2,398,
  HTTPS 5,029, HTTP/2 over TLS 6,277). The idle timeout counts from the worker's clock of the
  current turn of its event loop, so it can end as much earlier as the turn has run. Method and
  raw data: `bench/results/http-conn-alarm/`.
- **giong-http** (performance): the server reads a request line and every well-formed header
  line in one pass over their bytes, with the checks it made one after the other (a token
  method, a visible-ASCII target without `#`, `HTTP/1.1` or `HTTP/1.0`, a token name, a value
  without control bytes, CRLF), and goes through the separate checks only for anything else,
  to say what is wrong with it; it accepts and refuses exactly the heads it did. The server
  alone answers `/json` in 3.9% fewer instructions (4,934 instead of 5,137); `bench/instr`'s
  `http1` 1.8% fewer, giong-web's router 1.9%, the client over HTTP/1.1 1.7%, HTTPS 1.1%.
  Method and raw data: `bench/results/http-parse-head/`.
- **giong-http** (performance): an HTTP/1.1 request costs 8.9% fewer instructions
  (`bench/instr`'s `http1`: 7,439 instead of 8,169 on io_uring, server and raw client; 12.9%
  fewer for the server alone, 5,566 instead of 6,387) and no allocation (one before):
  `Response::json` and `Response::text` keep their constant `Content-Type` line borrowed
  instead of checking it and copying it into a new buffer, a `200 OK` status line is written
  in one copy, and the `Date` header is read from the worker's clock of the current turn of
  its event loop rather than from a clock read of its own (the text still changes with the
  second; it can lag by as long as the turn has run, as nginx's cached time does). The other
  HTTP cases went down too: giong-web's router 6.1%, the client over HTTP/1.1 3.7%, HTTP/2
  1.8% (2.3% for ten requests at once), HTTPS 2.2%, each with one allocation fewer per
  request; no case of `bench/instr` went up. Method and raw data:
  `bench/results/http-response-path/`.
- **giong** (performance): a `ShutdownSignal` (and so `until_shutdown`, which giong-http puts
  around every wait of a keep-alive connection) holds no reference to the runtime: making
  and dropping one touches no reference count shared by the workers, and it is 24 bytes
  instead of 32, which makes an idle HTTP/2 connection 8 bytes smaller.

### Fixed

- **giong-grpc**: `Metadata::add` refuses `keep-alive`, `proxy-connection`,
  `transfer-encoding` and `upgrade` with `GIONG-E4101`, as it already refused `connection`.
  HTTP/2 forbids these fields, so they could never be sent: a client call failed at send
  time with `GIONG-E4103`, whose fix text blamed the other end, and a server dropped them
  without a word ([#522](https://github.com/giong-run/Giong/issues/522)).
- **giong-http**: over HTTP/1.1, the body bytes that arrive with the request head now count
  toward `Server::min_body_rate`, as they already did over HTTP/2 and HTTP/3. A client that
  sent the head and the start of the body in one write got only the grace period before its
  next piece, not the grace plus what those bytes earn, and was cut with `GIONG-E1112` while
  keeping the rate. With `min_body_rate(1000, 200 ms)`, 1,000 bytes sent with the head then
  a 600 ms pause got 400 before and 200 now
  ([#525](https://github.com/giong-run/Giong/issues/525)).

## [1.5.5] - 2026-11-27

A build store, a fix for `giong dev` in SQLite projects, and faster uploads. `giong dev`
keeps one copy of each dependency build for all your projects: four projects from
`giong new` hold 401.3 MiB of builds instead of 645.8 (-37.9%), and cargo rebuilds nothing.
In a project from `giong new` (SQLite, the default), `giong dev` no longer restarts about
once a second while the service writes its database (63 restarts in a minute before, 1
now). `TcpStream::recv_into` and `UnixStream::recv_into` are public: a large body goes
straight into your own buffer, and the benchmark server's 1 MiB uploads take 129 µs of CPU
instead of 234. Thanks to [@concacotdua](https://github.com/concacotdua), whose `fast-gzip`
in 1.5.4 is now credited by name. No API is removed or changed.

### Added

- **giong-cli**: a build store, so the disk holds one copy of each dependency build for all
  your projects instead of one per project. After each build, `giong dev` replaces the files
  a registry or git dependency's build wrote with hard links to one copy in
  `~/.giong/store` when the bytes are the same; each project keeps its own `target/`, so
  cargo works as before (no shared lock, no binaries overwriting each other, and cargo sees
  every build as fresh: 0 units rebuilt). Four projects from `giong new`: 645.8 MiB of builds
  on disk became 401.3 MiB (-37.9%), in 0.3 s. `giong cache share ~/code` does the same for
  projects already built, `giong cache gc` removes what no project uses and keeps the builds
  under a budget (`GIONG_STORE_BUDGET`, default 30G), and `giong cache` says what it saves.
  New code `GIONG-E5025` (`StoreUnusable`).
- **giong**: `TcpStream::recv_into` and `UnixStream::recv_into` are documented, stable API
  (hidden until now; giong-http has received large bodies with them since 1.1). They
  receive straight into the free capacity of your own `Vec<u8>` and may be mixed with
  `recv` on one stream, so a large message whose size is known, such as a body after its
  head, is written there by the kernel instead of being copied out of the runtime's 16 KiB
  pool buffers. The benchmark lab's own server (`bench/giong`) now completes uploads this
  way: on a 4-vCPU cloud VM, a 1 MiB upload costs 129 µs of server CPU instead of 234 and
  moves 8.0 GB/s instead of 4.4 (Tokio 8.0); 64 KiB uploads move 11% more.

### Changed

- **giong**: the README lists outside contributors under *Contributors*, and the 1.5.4
  entry for giong-web's `fast-gzip` feature now credits its author by handle, which the
  1.5.4 release notes missed (thanks to [@concacotdua](https://github.com/concacotdua),
  [#512](https://github.com/giong-run/Giong/pull/512)).

### Fixed

- **giong-cli**: `giong dev` no longer restarts in a loop in a project made with `giong new`
  (SQLite, the default): the service's writes to `data/app.db-wal` and `data/app.db-shm`
  counted as a change, and each restart wrote them again, about once a second (63 restarts
  in a minute; 1 now). The watcher skips what the project's `.gitignore` ignores, except
  `.env`, which still restarts the service, and never watches SQLite files (`*.db`,
  `*.sqlite`, `*.sqlite3` and their `-wal`, `-shm` and `-journal` files)
  ([#514](https://github.com/giong-run/Giong/issues/514)).

## [1.5.4] - 2026-11-27

Safer paths and secrets, and faster gzip. `fs::Root` opens the paths that come from a
request, an upload or a configuration file beneath a directory and never outside it
(`GIONG-E0205`); on Linux the kernel itself refuses an escape (`openat2` with
`RESOLVE_BENEATH`), so no check can be raced. The PostgreSQL, MySQL and Redis clients wipe
the password, and everything they derive from it, from memory when they are done with it
(the login packets as soon as they are sent, the `Config` copy when it is dropped).
giong-web's new `fast-gzip` feature (off by default) gzips responses of up to 16 KiB with
libdeflate: on an 8 KiB JSON response, 31% less server CPU per request and 46% more
requests per second on one worker. No API is removed or changed.

### Added

- **giong**: `fs::Root` opens paths beneath a directory and never outside it, for paths that
  come from a request, an upload or a configuration file: `Root::new(dir)`, then `open`,
  `create`, `read`, `metadata`, `open_root` (a root beneath it), or
  `OpenOptions::open_in(&root, path)`. A path that is absolute, has a `..` component or goes
  through a symbolic link (wherever it points) is refused with `GIONG-E0205`
  (`Code::OutsideRoot`), and nothing is created or emptied. On Linux the kernel refuses it
  during the open, so no check made beforehand can be raced: `openat2` with
  `RESOLVE_BENEATH`, `RESOLVE_NO_SYMLINKS` and `RESOLVE_NO_MAGICLINKS`, as an io_uring
  operation on the io_uring driver; where a seccomp filter hides `openat2`, a walk with
  `O_NOFOLLOW` that refuses the same paths. macOS uses `O_NOFOLLOW_ANY`; Windows opens each
  component without following reparse points, refuses symbolic links and junctions, and
  checks where the file it opened is. Tokio and Node have nothing like it built in; Go
  1.24's `os.Root` is the same idea.
- **giong-web**: the `fast-gzip` feature (off by default) has `Compression` gzip bodies of
  up to 16 KiB at level 1, the default, with libdeflate in one call. On an 8 KiB JSON
  response, measured on bare metal: 31% less server CPU per request, 46% more requests per
  second on one worker and 43.5% more on four, a lower p99 at every load, and 4% smaller
  bodies. Responses without gzip are unchanged. Larger bodies and other levels keep the
  pure Rust compressor. The binary grows by about 90 KiB and building needs a C compiler. A
  new fuzz target checks both compressors against an independent decoder
  ([#429](https://github.com/giong-run/Giong/pull/429), thanks to
  [@concacotdua](https://github.com/concacotdua)).

### Security

- **giong-postgres**, **giong-mysql**, **giong-redis**: each `Config` wipes its copy of the
  password from memory when it is dropped, and so is every copy the client makes while
  logging in: the decoded URL, the packet or command that carries it (wiped once written),
  and what is derived from it (the SCRAM salted password and keys, including the cached
  ones, the MD5 hash PostgreSQL stores, and what MySQL's RSA login is built from before it
  is encrypted, padding included). Each of those buffers is sized so that it never grows,
  which would leave a copy behind in freed memory. A memory dump, or a bug that reads freed
  memory, no longer finds the password there; copies outside the client (the string the
  application passes in, the kernel's socket buffers) are not in its hands. Running queries
  does not change.

## [1.5.3] - 2026-11-27

Leaner HTTP/2, a fix for bodies that wait for `100 Continue`, and release binaries you can
verify. An idle HTTP/2 connection holds 2,518 bytes of heap instead of 3,318, and 6,397
instead of 9,683 over TLS: 8,000 idle HTTP/2 connections over TLS take 56.1 MiB instead of
81.2, and an HTTPS request takes 2.9% fewer instructions. Over HTTP/2 and HTTP/3, a request
body sent with `expect: 100-continue` is no longer cut while the handler works before
reading it. A server that faces clients directly can cap the connections one client address
holds (`Server::max_connections_per_ip`) and give a new connection a deadline for its first
request (`Server::first_request_timeout`), both off by default. Release binaries carry a
signed build provenance attestation, a CycloneDX SBOM and the list of crates compiled into
them, and `SECURITY.md` gives the threat model and how to report a vulnerability. No API is
removed or changed.

### Added

- **all crates**: `SECURITY.md`: how to report a vulnerability (a private GitHub advisory
  with a reproducer), which versions get fixes (the latest 1.x, as a patch release) and the
  threat model: what giong defends against (memory safety, remote peers, the servers it
  connects to, ipc peers, files a project commits) and what is not a vulnerability (code in
  the same process, building an untrusted project, volume, local root).
- **giong-http**: `Server::max_connections_per_ip` (off by default) caps the connections one
  client may hold on a worker: an IPv4 address, or an IPv6 /64 network. A client past it
  has its next connection refused at once, before an idle connection is closed to make
  room for it: `429 Too Many Requests` with `Retry-After: 1` and `GIONG-E1124`
  (`Code::HttpServerAddressLimit`) in the body without TLS, closed before the handshake
  with it, and a line on stderr at most once a minute. Without it one client could take
  every place under `max_connections`, since connections that have not sent a request are
  never closed to make room.
- **giong-http**: `Server::first_request_timeout` (off by default) gives a new connection
  that long, from the accept, to send its first request's head: one that has sent nothing
  is closed, one in the middle of a head gets `408`. Connections that send nothing held
  their place for `idle_timeout` (60 s) and up to `request_timeout` more; Go's
  `ReadHeaderTimeout` and ASP.NET Core's `RequestHeadersTimeout` are the same limit.
- **giong-cli**: release binaries come with a signed build provenance attestation (SLSA,
  through GitHub artifact attestations) and a CycloneDX SBOM (`giong-<version>-<target>.cdx.json`
  on the Release), for each archive and for the binary in it. `gh attestation verify
  ~/.giong/bin/giong --repo giong-run/Giong --signer-workflow
  giong-run/Giong/.github/workflows/release.yml` shows that an installed `giong` was built
  by the release workflow from the tagged commit. The binary also lists the crates
  compiled into it (cargo auditable, about 400 bytes), so `cargo audit bin`, Trivy, Grype
  or osv-scanner can check it for known advisories.

### Changed

- **giong-http** (performance): an idle HTTP/2 connection holds 24% less memory, and one over
  TLS 34% less: 2,518 bytes of heap instead of 3,318 (`bench/instr`'s `idle-h2`), and 6,397
  instead of 9,683 over TLS (the new `idle-h2-tls`); 8,000 idle HTTP/2 connections over TLS
  take 56.1 MiB instead of 81.2. An HTTP/2 connection now goes on in a task of its own once
  the TLS handshake picks `h2` or the HTTP/2 preface arrives, and the task that accepted it
  ends: that task was as large as the HTTP/1.1 state, which an HTTP/2 connection never uses,
  and it stayed beside the HTTP/2 state for as long as the connection lived.
  `Server::serve_connection` still serves its connection to the end in the future it
  returns.
- **giong-tls** (performance): a receive on an established stream no longer holds room for
  the handshake's sends (a key update or an alert goes out without waiting, as it already
  did), so a waiting `TlsStream::recv` future is 136 bytes instead of 640; the rare sends of
  kernel TLS before a write (a key update) are boxed, and the in-process write keeps its
  arguments once: a `TlsStream::write_all` future is 496 bytes instead of 624. An idle HTTPS
  connection takes 5,141 bytes of heap instead of 5,285, and an HTTPS request 2.9% fewer
  instructions (`bench/instr`'s `https`, client and server).
- **giong** (performance): `TcpStream::write_all` and the other stream writes keep their
  arguments once: a write future is 240 bytes instead of 296. Every idle connection of
  giong-http keeps one, so an idle HTTP/1.1 connection takes 1,262 bytes of heap instead of
  1,318. Instructions per operation went down by 0.1 to 1.1% in the other HTTP, TCP and
  database cases of `bench/instr` and are unchanged in the rest; allocations are unchanged
  everywhere. Method and raw data: `bench/results/h2-idle-memory/`.

### Fixed

- **giong-http**: over HTTP/2 and HTTP/3, a request body sent with `expect: 100-continue`
  is no longer cut while the handler works before reading it. The wait for the body (the
  request timeout, and `Server::min_body_rate` when it is on) now starts when the handler
  asks for the body, which is when `100 Continue` goes out, as over HTTP/1.1. Before, a
  handler that spent longer than the timeout or the rate's grace period before reading (an
  authorization check, say) got `GIONG-E1112`, because the client was still waiting for
  `100 Continue` ([#492](https://github.com/giong-run/Giong/issues/492)).

## [1.5.2] - 2026-11-27

Leaner connections and a round of hardening. An idle TLS connection holds 5.2 KiB of heap
instead of 10.8, an idle HTTP/1.1 connection 1,318 bytes instead of 2,062, and an HTTP/1.1
client request with its response costs 7 allocations instead of 11. `Server::min_body_rate`,
off by default, cuts request bodies that trickle in; an HTTP/2 body streamed in pieces is no
longer cut after `request_timeout` while it keeps arriving; and every dependency passes a
supply-chain gate. Dev kit fixes: images from `giong image` run `giong new` services, `giong
routes` and `giong openapi` work on new web projects, and `giong db migrate` and `giong bench`
say what went wrong. No API is removed or changed.

### Added

- **giong-http**: `Server::min_body_rate(bytes_per_sec, grace)`, off by default: a request
  body read as a stream that arrives slower on average than the rate once the grace period
  is over is cut with `GIONG-E1112`, over HTTP/1.1, HTTP/2 and HTTP/3. Only the time the
  server waits for the client counts, not the time a handler takes with a piece. Without
  it, `request_timeout` bounds each piece but not the body, so one byte every 29 s held a
  handler and its connection or stream for ever (the slow-POST form of slowloris;
  [#267](https://github.com/giong-run/Giong/issues/267)).

### Changed

- **giong-http** (performance): the client does less per request. An HTTP/1.1 request and
  its response cost 7 allocations instead of 11 and 8% fewer instructions (`bench/instr`'s
  `http1-client`, client and server together); over HTTP/2, 14 allocations instead of 22 and
  5% fewer instructions (`h2`), 6% fewer with ten streams in flight (`h2-streams`). The
  pieces: HTTP/2 request fields borrow the request's headers instead of copying them, a
  standard method is not copied, the request's description is made only when it times out,
  the URL's host is shared with the origin its connection is looked up by, a response's
  head and body share one allocation over HTTP/2, the URL is parsed with byte searches, and
  each well-formed header line of a response is read in one pass. No API change; the same
  heads and URLs are refused, with the same messages. Method and raw data:
  `bench/results/http-client-cost/`.
- **giong-http** (performance): an idle connection holds less memory. HTTP/1.1: 1,318 bytes
  of heap instead of 2,062 (−36%, `bench/instr`'s `idle-http1`); HTTP/2: 3,318 instead of
  4,566 (−27%, `idle-h2`); HTTPS: 5,285 instead of 6,069 (−13%, `idle-https`). 8,000 idle HTTPS
  connections to one worker take 46.7 MiB of resident memory instead of 52.6, and over
  HTTP/2 with TLS 81.2 MiB instead of 104.4 (−23%, `bench/tls-idle.sh`). A connection's
  future keeps across an `.await` only what waiting for the next request needs: the request
  being answered, the response being written and the receipt of a body still on its way
  live in states of their own, and the rarer, larger waits (a body that is still arriving,
  a file or large body sent from where it is, the HTTP/2 preface and the last close) run in
  heap blocks the worker reuses, so that an idle connection is no longer as large as the
  largest of them. Requests take fewer instructions as well, because a handler's future is
  now made in its heap block instead of copied there, and the block is taken and given back
  with less work: `http1` −1.5%, `web` −2.3%, `http1-client` −0.5%, `https` −0.4%, `h2`
  −0.3%, `h2-streams` −0.2% (`bench/instr`, io_uring); in `bench/giong-http`, a JSON response
  takes 2.8% fewer instructions and a 64 KiB body or file 3.1% fewer. Allocations are
  unchanged. Method and raw data: `bench/results/idle-conn-memory/`.
- **giong-tls** (performance): an idle TLS connection, rustls in the process, holds 6.1 KiB
  of heap instead of 10.8 (−44%, `bench/instr`'s `idle-https`); 8,000 idle HTTPS connections
  to one giong-http worker take 52.8 MiB of resident memory instead of 89.8. rustls now runs
  through its unbuffered API: received bytes are processed from a scratch buffer each thread
  shares, and a connection keeps bytes of its own only while it holds part of a record,
  where rustls' buffered connection kept a 4 KiB receive buffer for the life of every
  connection. Outgoing records go through scratch buffers each thread shares as well. HTTPS
  requests take 1.1% fewer instructions, and `bench/tls.sh` measured no loss on any endpoint.
  A client that sends 0-RTT data to an acceptor made with `TlsAcceptor::from_rustls` and a
  `max_early_data_size` above 0 now gets a `GIONG-E2005`-coded refusal, as with kernel TLS,
  where giong-tls never read that data. Method and raw data:
  `bench/results/tls-idle/`.

### Fixed

- **giong-cli**: `giong bench` stops at once with `GIONG-E5063` when the service answers every
  request with an error status, such as a 404 for a path it has no route for, and says to
  give `--path`. `giong bench --against main` in a project from `giong new` asked for `/`,
  which has no route there: it measured how fast the service says 404 through every round
  (the probe even picked the rate from those answers) and printed a comparison of them before
  reporting that 100% of requests failed.
- **giong-cli**: `giong db migrate` on PostgreSQL reports a failed migration at a line inside
  the file. psql names the line where the failing statement ends, so a last statement
  without its `;` was reported one line past the end of the file, and one with an unclosed
  parenthesis several lines past it (psql reads on to the end of the script).
- **giong-http**: over HTTP/2, a request body read as a stream is no longer cut after
  `request_timeout` while its pieces keep arriving: the timeout counts from the last piece,
  as over HTTP/1.1 and HTTP/3 and as documented. Every giong-grpc client-streaming or
  bidirectional call longer than 30 s was cut with `GIONG-E1112`
  ([#470](https://github.com/giong-run/Giong/issues/470)).
- **giong-cli**: an image from `giong image` now runs a service from `giong new` the way its
  Dockerfile does. It sets `LISTEN=0.0.0.0:<port>`: without it the service listened on
  `127.0.0.1` inside the container, so `docker run -p 8080:8080`, which `giong image` prints,
  reached nothing. For a SQLite project (`DATABASE_URL=sqlite:...` in `.env.example`, the
  default of `giong new`) it keeps the file in a `/data` volume owned by nonroot, with
  `DATABASE_URL=sqlite:///data/<file>`: before, the service exited at start with
  "Permission denied", since nonroot cannot write to `/app`. `docker run -e` still sets other
  values.
- **giong-cli**: `giong new rusqlite` is refused with `GIONG-E5030`, as `giong new serde` is.
  The project it made depends on the `rusqlite` crate (SQLite is the default database), so
  its own crate of the same name did not build: `error[E0464]: multiple candidates for
  rmeta dependency rusqlite`.
- **giong-cli**: `giong routes` and `giong openapi` work on a web project from `giong new`. The
  template depended on giong-mcp without its `web` feature, which adds the routes tool they
  ask, so both failed on every new project with `GIONG-E5058: the service's giong-mcp has no
  routes tool`. The project already depends on giong-web, so the feature adds nothing to build.
- **giong-cli**: a dependency version requirement whose last part is 4294967295 (such as
  `^4294967295`) no longer overflows while `giong` checks the manifest: a panic in a debug
  build and a wrong answer in a release one.

### Security

- **giong-cli**: the dashboard's send box reaches only this machine, as documented: it
  accepted any host that began with `127.`, so a name such as `127.0.0.1.example.com` was
  looked up in DNS and the request went to another machine. Only an IPv4 loopback address,
  `localhost` or `[::1]` passes now.
- **giong-cli**: `giong upgrade --self` and the install script refuse a redirect from an
  https download to plain http and ask for TLS 1.2 or later, so a network in the middle can
  never hand over another archive together with its matching `.sha256`. A mirror named
  with `http://` in `GIONG_DOWNLOAD_URL` still works.
- **all crates**: a supply-chain gate (`deny.toml`, cargo-deny): RustSec advisories are
  checked every day and on every dependency change, licenses must be permissive and crates
  come from crates.io only. The test client's `quinn-udp` moves to 0.5.16 for
  RUSTSEC-2026-0538 (a development dependency only; no published crate used it).

## [1.5.1] - 2026-11-26

The first round of fixes after 1.5.0, and the dev kit on SQLite. `giong new` writes a users API
on SQLite by default, so a new project builds, passes its tests and serves with nothing to
install or start, and `giong db` works on it. `giong upgrade` moves a project and the command to
the newest release, and `giong doctor` says when one is out. `giong dev` never serves code older
than the files: a change that does not build or start stops the old build and says why. Every
crate runs on Windows now, Unix sockets included. A worker gives back the memory of a burst of
tasks or timers, and a sleeping worker costs fewer instructions. Security fixes in
`giong-cli` and `Record`, and many dev kit fixes. No API is removed or changed.

### Added

- **giong-cli**: `giong new` writes the users API on SQLite: `--db sqlite`, and the web
  template's default, so a new project builds, passes its tests and serves with nothing to
  install or start (no Docker, no database server). The database is the file
  `data/<name>.db`, compiled in by rusqlite (feature `bundled`); the project's `src/db.rs`
  runs every query on giong's blocking lane (`giong::spawn_blocking`), with one write
  connection and a few read connections in WAL mode shared by every worker, so a query never
  holds up a worker and writes queue instead of failing with `database is locked`. Its tests
  use a file of their own each, its CI workflow starts no service, its Dockerfile keeps the
  file in a `/data` volume. `--db sqlite,redis` adds the Redis cache; `--db none` writes the
  service without a database (what `giong new` wrote without `--db` before).
- **giong-cli**: `giong db` works on SQLite projects (a rusqlite dependency): `up` starts
  nothing and writes `DATABASE_URL=sqlite:data/<name>.db` into `.env` when it names no SQLite
  file; `migrate`, `status` and `new` work through the `sqlite3` shell, each file in one
  transaction, also before `.env` exists; `reset --yes` drops every table of the file when
  it is inside the project and keeps the file, so a running service carries on.
- **giong-cli**: `giong upgrade` moves every giong crate of a project to the newest release
  (or `--to`): the version of each giong dependency in every `Cargo.toml` of the workspace,
  written as it was written (`"1.4"` becomes `"1.5"`), then `cargo update`, the release's
  `rust-version` against rustc and the project's own, and `cargo check`; every file is put
  back if a step fails. It refreshes the agent files `giong ai init` wrote, updates the
  command first when the release is newer than it, and `--dry-run` lists the edits.
  `giong upgrade --self` updates the command the way it was installed (the install script's
  archive with its SHA-256, or `cargo install`). Codes `GIONG-E5093` to `GIONG-E5098`.
- **giong-cli**: `giong doctor` reads the project's `Cargo.lock`: giong crates on different
  releases (`GIONG-E5091`), a newer giong release out (`GIONG-E5090`, asked of crates.io
  through `cargo info` at most once a day; `--offline` skips it, `GIONG_LATEST` answers it)
  and the command older than it (`GIONG-E5092`).
- **giong**: Unix domain sockets on Windows. `UnixListener` and `UnixStream` work there
  (Windows 10 version 1803 and later, Server 2019 and later) through Winsock's `AF_UNIX`,
  connected and accepted through the completion port like TCP. `UnixStream::pair` connects
  two sockets through a short-lived listener in the temporary directory, since Windows has
  no `socketpair`. Three codes say what Windows cannot do: `GIONG-E0060`
  (`Code::UnixSocketInUse`, a file is already at the path: giong never removes it),
  `GIONG-E0061` (`Code::UnixPathTooLong`, over the 107 bytes Winsock takes) and
  `GIONG-E0062` (`Code::UnixSocketsUnavailable`, a Windows without them).
- **giong**: `net::UnixSocketAddr`, the address `local_addr` and `peer_addr` of Unix sockets
  return: the standard library's Unix `SocketAddr` on Unix, a type with the same
  `as_pathname` and `is_unnamed` on Windows, whose standard library has none.
- **giong**: the `unstable-udp-offload` feature builds on Windows. `send_to_with` and
  `send_segments_to` split a send into datagrams with `UDP_SEND_MSG_SIZE` where Windows has
  it (`gso_supported` says; Windows 10 22H2 does), `set_gro` turns on receive coalescing
  (URO) on the versions that have it, `set_recv_ecn` and `SendOptions::ecn` read and write
  the ECN bits (`IP_ECN`), `set_recv_local_addr` and `SendOptions::source` use `IP_PKTINFO`, and
  `set_dont_fragment` sets "don't fragment" with the path MTU left to the caller. Datagrams
  that a shared port's thread hands to the workers' sockets carry their control messages
  too. Windows refuses ECN 3 (CE) on a send with `WSAEINVAL`, and where it has no ECN the
  bits are left out of the datagrams sent.
- **giong-tls**: Windows. `TlsConnector::with_system_roots` reads the roots Windows trusts
  for TLS servers from its `ROOT` certificate store, without those in `Disallowed`. Kernel
  TLS stays Linux's: `ktls_support()` says "Windows has no kernel TLS", so `Ktls::Auto`
  keeps connections in the process and `Ktls::Required` fails with `GIONG-E2009`.
- **giong-http**, **giong-web**: Windows. `Server::min_free_memory` reads the memory left
  from the machine's available memory and, in a job object with a memory limit (a Windows
  container), from that limit.
- **giong-mcp**: Windows. The process figures come from the process's own counters
  (working set, handles, threads, start time). A Unix socket there needs a token, as TCP
  does, since giong-mcp cannot restrict the socket file to one user on Windows.
- **giong-compat**, **giong-postgres**, **giong-mysql**, **giong-redis**, **giong-grpc**,
  **giong-quic**: Windows. A database host given as a Windows path (`C:\run\pg`) is a Unix
  socket, as a path starting with `/` is elsewhere. giong-quic runs without ECN on a Windows
  that has none, as QUIC allows.

### Changed

- **giong-cli**: `giong new` no longer warns on Windows that the project's crates do not build
  there (`GIONG-E5034`, "use WSL 2"). Every crate builds and passes its tests on Windows since
  1.5, and CI now builds, tests and starts the projects `giong new` writes on Windows (those
  that need no database server). `giong doctor` drops its matching note, and its JSON key
  `windows_runtime_only` is now `false`.
- **giong-cli**: `giong dev` never serves code older than the files. A change that does not
  compile, or that compiles and then stops before it serves (a panic at start-up, a port it
  cannot bind, no bind within `--ready-timeout`), now stops the build that was running too and
  closes the port, so a request is refused at once instead of being answered by the old build.
  The cause is shown with its code, the compiler's errors or the service's last lines, and the
  fix: in the terminal, in `giong dev status` (`state` `failed`, and a new `failure` object in
  its JSON and in `.giong/dev.json`) and at the top of the dashboard. The next save builds and
  starts again; a service that stops by itself later is reported the same way and is not
  restarted in a loop. `giong dev status` also says `starting` while a new build starts.
- **giong-cli**: `giong new` without `--db` writes the web template on SQLite instead of the
  hello service; `--db none` keeps the old output. The grpc and worker templates still
  default to no database.
- **giong**: a worker that goes to sleep reads the clock for `Handle::pulse` from
  the clock `Instant` reads (`CLOCK_MONOTONIC`, `CLOCK_UPTIME_RAW` on macOS) directly
  instead of through `Instant`, which saves about 250
  instructions per sleep: a small TCP echo costs 7.2% fewer instructions on io_uring and
  5.7% fewer on epoll, an HTTP/1.1 request about 2.9% and 2.6% fewer (Unix; Windows is
  unchanged) ([#402](https://github.com/giong-run/Giong/pull/402)).
- **giong**: each turn of a worker's event loop no longer calls out of line the checks that
  almost always find nothing to do (deferred closes, timers, the io_uring completion queue,
  the empty list of finished resources): `yield_now` costs 25.6% fewer instructions on
  io_uring and 14.6% fewer on epoll, `spawn` 18.3% and 9.5% fewer, a small TCP echo about
  4% fewer ([#288](https://github.com/giong-run/Giong/issues/288)).
- **giong**: on Windows a TCP or Unix stream is non-blocking from the start, as on macOS,
  so a send made outside the driver (giong-compat's, giong-tls') never holds the worker on
  an accepted socket that has not met the driver yet.

### Fixed

- **giong**: `Budget::set_limits` with a memory limit below a `Budget::reserve` that is
  waiting fails that reservation with `GIONG-E0081`, as it would have failed when asked.
  Before, it stayed first in the queue, could never be granted, and every reservation of
  the budget after it waited for ever (`try_reserve` refused them all)
  ([#412](https://github.com/giong-run/Giong/pull/412)).
- **giong-cli**: an HTTP answer with a chunk size near the largest number (such as
  `ffffffffffffffff`) no longer panics `giong record replay`, the dashboard's request box or
  the giong-mcp client of `giong top` and `giong routes`: it is reported as a chunk cut short.
  The record and dashboard client also no longer copies a chunked body after every read to see
  whether it is complete.
- **giong-cli**: `giong db migrate` and `giong db reset` no longer hang forever on a long
  migration that prints as it runs (rows from a `SELECT`, `NOTICE` lines). giong wrote the
  whole script to the client before reading its output, so once the client had filled its
  output pipe and giong had filled the input pipe, both waited on each other. The script is now
  written while the output is read.
- **giong-cli**: `giong dev` without a ready signal (Windows, a giong older than 1.5, a
  service without giong) no longer takes another process accepting on the service's port
  for the new build having started. A build that then failed to bind it was reported as
  serving and then as a later crash; it is now a failed start, whose finding names who
  holds the port.
- **giong-cli**: `giong upgrade` reads a dependency's version only when it is one string. In a
  Cargo.toml whose inline table ends early at a stray `}`, a version such as
  `"1.4" }x = ["a"` was taken whole, and the edit replaced the bytes between the strings,
  leaving other values in the file. Found by the manifest fuzz target.
- **giong-cli**: `giong test` no longer waits for a process a test started and left running (a
  server it never stopped). That process kept the output pipes open, so a suite that passed in
  seconds was reported as timed out after 30 minutes. The run now ends with cargo and stops
  what the tests left in its process group, so it does not hold a port into the epoll run.
- **giong-cli**: test output that is not UTF-8 no longer stops `giong test` reading it. The
  test went on writing into a closed pipe and failed with `Broken pipe`. Such bytes are now
  shown replaced, as in `giong dev`. `giong check`, `giong dev` and `giong upgrade` read
  cargo's output the same way.
- **giong**: the compute lane no longer remembers every budget that ever ran a closure in it.
  Each budget's fair-queue entry stayed after its last closure, even once the budget was
  dropped, so a server that makes a budget per tenant (or per API key) and drops it when the
  tenant goes quiet grew by one entry per budget for as long as it ran. Idle entries of dropped
  budgets are now swept whenever the entries double, at O(1) per new budget; a budget that is
  still alive keeps its place in the queue as before.
- **giong-cli**: on Windows (and for a project whose giong is older than 1.5) `giong dev`
  counts a new build as started only once it accepts connections on its `LISTEN` address,
  within `--ready-timeout`, as it already did on Unix. Before, a build that was alive
  300 ms after it started counted as serving, so one that crashed in a slow start-up was
  reported as ready and then as a later crash (`stage: "exited"`), not as a failed start.
- **giong-cli**: a `giong dev` whose new build cannot bind its port (`GIONG-E5014`) stays in
  `giong dev status --all` and `giong dev stop --all`. Naming the process that holds the port
  read the list of running `giong dev` processes, and the runner took its own entry for a
  stale one (a process never matches itself there) and removed it.
- **giong**: `Builder::spin_before_park(Duration::MAX)` no longer panics the first time a
  worker is idle; a spin longer than a century counts as a century
  ([#298](https://github.com/giong-run/Giong/issues/298)).
- **giong-postgres**, **giong-mysql**: `Pool::wait_timeout(Duration::MAX)` no longer panics
  on the first `get`; a wait longer than a century counts as a century (no limit)
  ([#298](https://github.com/giong-run/Giong/issues/298)).
- **giong-mysql**: `Config::statement_timeout(Duration::MAX)` is sent as the longest each
  server takes (a year; about 49 days for MySQL's `max_execution_time`) instead of a number
  no server accepts, which made every connection fail
  ([#298](https://github.com/giong-run/Giong/issues/298)).
- **giong**: `fs::read` of a file whose length is more than memory holds (a sparse disk
  image or core dump is enough) returns `GIONG-E0204` (`FileTooLarge`, kind `OutOfMemory`)
  instead of aborting the whole process; every allocation it makes is fallible now
  ([#296](https://github.com/giong-run/Giong/issues/296)).
- **giong-cli**: a chunk size written with a sign (`+5`) is refused as not hex by `giong bench`,
  `giong record replay`, the dashboard's request box and the giong-mcp client of `giong top` and
  `giong routes`, instead of being read as 5 (`usize::from_str_radix` takes a leading `+`).
- **giong-web**: the recorder's JSON key unescaping needs four hex digits after `\u`, so
  `\u+041` is no longer read as `A`.
- **giong-cli**: `giong image --add` no longer panics on a file whose path is longer than 100
  bytes and has names that are not ASCII (Vietnamese, Chinese, Japanese...): the path was cut
  at a byte count to fit the tar header, which could fall inside a character. A file name that
  is not UTF-8 is refused with `GIONG-E5073` instead of being renamed in the image, where the
  service would not find it.
- **giong-cli**: giong's own checks in `giong check` read `'\''` (a quote character) to its
  end. They took the escaped quote for the closing one, so in code such as `['\'','"']`
  the next quote opened a string that hid the code after it, and a blocking call there
  (GIONG-E5006) was not reported.
- **giong-cli**: `giong db` no longer panics on a database URL with a non-ASCII character
  right after a `%` (such as a password `p%€`): the two bytes after the `%` cut the character.
  The `%` is now kept as written, as for any `%` not followed by two hex digits.
- **giong-postgres**, **giong-mysql**, **giong-redis**, **giong-http** (proxy URLs): a `%`
  followed by a sign and a hex digit (`%+5`) is refused as a `%` not followed by two hex digits,
  as the error already said, instead of being read as byte 5 (`u8::from_str_radix` takes a
  leading `+`). The query-name decoding of `giong record` and giong-web's recorder keeps such
  a `%` as written.
- **giong-quic**: a connection that dies while it waits to be accepted (idle timeout, the
  peer closed or reset it) leaves the accept queue and frees its place in the bound of
  1,024 connections not yet accepted. Before, an application that accepted slowly could
  find its endpoint refusing every new client because the queue was full of connections
  that no longer existed, and `accept` then handed out those dead connections first
  ([#222](https://github.com/giong-run/Giong/issues/222)).
- **giong**: on Linux, `fs::read_dir` reads a directory on a network or FUSE filesystem (NFS,
  SMB, 9p, Ceph, FUSE, or any filesystem giong does not know as local) on the blocking lane,
  so a batch that takes a round trip, or hangs with its server, holds up one blocking thread
  instead of the worker and every task on it. So is the rest of a directory once one batch
  took a millisecond or more on the worker (a cold disk). Local directories are read as
  before: listing 10,000 entries on tmpfs takes the same time
  ([#413](https://github.com/giong-run/Giong/pull/413), [#259](https://github.com/giong-run/Giong/issues/259)).
- **giong-cli**: the curl lines of `giong routes`, `giong openapi` (`x-codeSamples`) and the
  dashboard quote a method that holds more than letters, digits, `-` and `_`. HTTP allows
  `|`, `&`, `$` and a backquote in a method, and the method comes from the service, which
  `--mcp` can point at someone else's: a pasted line ran what the method held. The
  dashboard's "Copy as curl" of a recorded request quotes it too: that method came from
  whatever client called the dev service.
- **giong**: a burst of tasks or timers no longer keeps its memory for good. A worker's task
  table, run queue and timer table only grew, so a service that once held a million tasks
  kept about 110 MB per worker after they had all finished; the worker now gives a mostly
  vacant table back before it sleeps, and hands out low slots first while something near the
  end of the table keeps it big. One million sleeping tasks on one worker: 120 MB left after
  `malloc_trim` before, 9 MB now (3 MB without timers). Spawning and timers cost no more
  instructions.
- **giong-web**: `Record` redacts the value of every header whose name says secret by the
  rule it already applies to fields (`X-Session-Token`, `Private-Token`, `X-Goog-Api-Key`,
  `X-CSRF-Token`), not only the six it names, and the parts of a `multipart/form-data`
  body (what a browser's `FormData` sends) whose field name says secret. Before, those
  values went into the recording as they were. `keep_field` keeps a header too.
- **giong-web**: `Record` redacts the secret keys inside a JSON part of a
  `multipart/form-data` body (metadata sent beside a file, by its content type or a
  content that starts with `{` or `[`), as it does in a JSON body.
- **giong-cli**: the tests that `giong new` writes for a web service with SQLite give each
  test its own database file. The name came from the clock alone. On macOS, where the clock
  ticks in microseconds, two tests starting at once could share one file, and the first to
  finish deleted it under the other.
- **giong-cli**: the tests that `giong new --template worker` writes give each test its own
  Redis queue. The name came from the clock alone. On macOS, where the clock ticks in
  microseconds, two tests starting at once could share a queue and take each other's jobs.
- **giong-cli**: a new build that stopped at start-up while the previous one kept serving was
  reported only in the terminal: `giong dev status` said `serving` and the dashboard `running`,
  so a person or an agent tested the old code without knowing.
- **giong-cli**: after the service stopped by itself, `giong dev` kept its listening socket
  open, so a client waited in a queue nobody took from instead of being refused.
- **giong-cli**: after a failed build, a change to `.env` alone restarted the binary of the
  last build that worked, which is older than the files; it now builds.
- **giong-cli**: a service that panics because its port is in use is reported as
  `GIONG-E5014` naming the process that holds the port, now on Windows too (`netstat`), and
  saying so when that process is `giong dev` itself (the service bound the address with
  another listener than giong's).
- **giong-cli**: `giong dev` no longer binds `LISTEN` for a project that does not depend on
  giong at all (no giong in `Cargo.lock`): nothing in such a service takes the socket, so it
  only kept the service from binding its own port.
- **giong-cli**: on Windows, `giong dev` runs a copy of each build (`giong-dev/` next to
  cargo's file), because a running program there cannot be replaced: cargo's next build
  failed with "Access is denied" for as long as the service ran.
- **giong-cli**: `giong db up` no longer adds `.giong/` to a `.gitignore` that lists
  `/.giong` (as every `giong new` project does).
- **giong-compat**, **giong-tls**: on Windows a send they make outside giong's driver hands
  Winsock at most 1 MiB, as giong's own stream sends do (#360): Winsock takes the whole of
  a send while the socket's buffer has room, and would hold all of it for a peer that has
  stopped reading.
- **giong**: on Windows, `TcpStream::shutdown` and `UnixStream::shutdown` of the read half
  end a `recv` or `read` that waits, with the end of the stream, as on Unix; Windows left
  it waiting until the peer closed (giong-redis' client kept a task and a socket for each
  dropped connection to a server that kept its side open). A `recv` or `read` started after
  that shutdown returns the end of the stream too, where Windows fails it with
  `WSAESHUTDOWN`.

### Security

- **giong-cli**: `giong bench --against` builds the older commit under `~/.giong/bench`
  (or `$GIONG_HOME/bench`) instead of the temporary directory, and the release check of
  `giong doctor` and `giong upgrade` runs `cargo info` in `~/.giong`. Cargo reads
  `.cargo/config.toml` from every folder above the one it runs in, and on a shared Linux
  machine any user can make `/tmp/.cargo/config.toml`: its `build.rustc-wrapper` ran as the
  user who benchmarked, and a source replacement could name another latest version.
- **giong-cli**: `giong db` no longer puts the password of a `DATABASE_URL` (or
  `REDIS_URL`) on a client's command line, which every user of the machine can read
  (`ps`, `/proc/PID/cmdline`). `psql` gets the URL without its password and the password in
  `PGPASSWORD`; `redis-cli` gets it in `REDISCLI_AUTH`, and the user in `--user`. MySQL
  already used `MYSQL_PWD`.
- **giong-cli**: `giong db` also keeps two other forms of password off a client's command
  line: a `password=` in a PostgreSQL URL's query (given to `psql` in `PGPASSWORD`, winning
  over one before the host as libpq does) and the older `redis://secret@host` form with no
  user (given to `redis-cli` in `REDISCLI_AUTH`).
- **giong-cli**: `giong upgrade --self`, `giong clean` and `giong bench --against` no longer
  work in temporary folders whose names another user of the machine can guess
  (`/tmp/giong-upgrade-<pid>`, `/tmp/giong-clean-probe-<pid>`, `/tmp/giong-bench-<repo>-<commit>`).
  On a shared Linux machine that user could make the folder first, between giong removing an
  old one and making it again, and swap the checked download before it was installed, or add
  a build script that cargo then ran as you. The download and the compiler probe now use a new
  folder giong made with mode 0700, and the older commit of `--against` is checked out inside
  `giong-<uid>`, a folder only you can enter (a folder of that name made by anyone else, or a
  link, is refused).
- **giong-cli**: `giong doctor` reads `.env` and `.env.example` only as plain files, as
  `giong env`, `giong db` and `giong bench` already do: a cloned repository that commits
  `.env.example -> ~/.aws/credentials` no longer gets the key names of that file into the
  report. A linked file is reported, not read
  ([#411](https://github.com/giong-run/Giong/pull/411)).

## [1.5.0] - 2026-11-25

The developer kit and runtime 1.5. The new `giong` command (crate `giong-cli`) starts, runs,
checks and ships a service the way agents and people work: `giong new` writes a project that
builds and passes its tests from the first minute, `giong dev` rebuilds on every save without
refusing a request, and `giong check`, `fix`, `test`, `db`, `env`, `top`, `bench`, `image`,
`record` and `dashboard` cover the rest of the loop. `giong mcp` serves them all as tools to
coding agents, and every problem comes with a code and a fix. The runtime gains blocking and
compute lanes, budgets per tenant, child processes and signals, `giong::ipc` message channels
between processes, and request tracing, which giong-mcp's `slow_requests` tool uses to say why
a request is slow. In containers, giong raises the soft open-files limit and sizes its workers
to the CPU limit. Lookups of one name at the same time share one query, and on io_uring a peer
that keeps sending to a task that stopped reading no longer grows memory without bound. No API
is removed or changed.

### Added

- **giong**: blocking and compute lanes (`giong::lane`): `spawn_blocking(f)` runs a closure that
  waits (`std::fs`, C libraries, `getaddrinfo`) on a pool of up to 128 threads
  (`Builder::max_blocking_threads`); `spawn_compute(f)` runs CPU-bound work on at most one
  thread per CPU of the process's budget (`Builder::compute_threads`), at nice +10 (the utility QoS class on macOS, below-normal priority on Windows) so the
  workers get their core back as soon as they have work; `try_spawn_compute(f)` refuses
  with the new code `GIONG-E0014` (`Code::ComputeBusy`) once `Builder::compute_backlog`
  closures wait. All three return a `Send` `BlockingHandle<T>` that resolves to
  `Result<T, JoinError>`; a panic stays in the handle. `Handle::spawn_blocking`,
  `Handle::spawn_compute` and `Handle::try_spawn_compute` work from any thread, and
  `Handle::lane_stats()` reports threads, busy threads and queued closures. With one
  CPU-bound job per CPU running next to an echo server, the 99th percentile echo time
  stays at the idle level with the compute lane and grows several times without its
  lower priority or with Tokio's `spawn_blocking` (`bench/lanes.sh`, numbers in
  `bench/results/lanes/`). The drivers' file pool stays separate, so application
  jobs cannot starve file operations.

- **giong**: budgets per tenant (`giong::budget`): a `Budget` gives one tenant (a customer, an API
  key, a class of traffic) limits of its own (`Limits::tasks`, `memory`, `io`, `compute`)
  and charges each resource to the tenant while it holds it. `Budget::spawn`,
  `Budget::reserve` and `Budget::spawn_compute` wait for room, in order; `try_spawn`,
  `try_reserve` and `try_spawn_compute` refuse with the new code `GIONG-E0080`
  (`Code::BudgetFull`), and a reservation larger than the whole budget fails with
  `GIONG-E0081` (`Code::BudgetTooSmall`). `giong::spawn` and `giong::spawn_compute` inside a
  task of a budget charge the same budget; `Budget::enter(fut)` runs a future in a budget
  without a task of its own; `budget::current()` and `Budget::stats()` tell which budget
  runs and what it holds; `Budget::set_limits` changes the limits at run time. An I/O
  operation started in a budget holds one of its I/O slots until the kernel completes it:
  when its future is dropped, the slot stays with the operation's buffers until the
  cancellation completes. The compute lane keeps one queue per budget and serves the one
  that has used the least compute time for its `Limits::compute_weight`, so a tenant with
  long jobs cannot make another tenant's short jobs wait behind them. Code that uses no
  budget pays one test per operation start: 0 to 0.3% more instructions per operation
  (`scripts/instr.py`), and a spawn takes 1.5-1.9% fewer than before. In a container of 1 CPU
  and 128 MiB with tenant A sending far more than the box can serve, tenant B keeps its
  in-deadline successes with budgets, and loses them all without (`bench/tenants.sh`,
  numbers in `bench/results/tenants/`).
- **giong**: on Linux a runtime raises the soft limit on open files (`RLIMIT_NOFILE`) to the
  hard one when it is built, once per process, as Go programs do. containerd, and so most
  Kubernetes nodes, starts containers at 1,024 soft and 524,288 hard, which stopped a
  server near 1,000 connections. `Builder::raise_open_files_limit(false)` keeps the soft
  limit.
- **giong-http**: a server that cannot accept a connection because the process is out of file
  descriptors (`EMFILE`, `ENFILE`) says so on stderr, at most once a minute per worker, with the
  limits on open files: `GIONG-E1123` (`Code::HttpServerOutOfFiles`). It said nothing before,
  while new clients waited in the listen queue.
- **giong-mcp**: `overview` has a `limits` object (CPUs, CPU quota, memory limit, `pids.max`
  and `pids.current`, soft and hard open files, read from the cgroup and `/proc`), says in
  `runtime.workers_from` whether the worker count came from the CPUs, the CPU quota or the
  program, and warns when four fifths of `pids.max` are in use.
- **rest-api example**: a `Dockerfile` (a 44 MB distroless image) and a `compose.yaml` that
  runs it with PostgreSQL and Redis, a CPU and a memory limit, and the lines that allow
  io_uring.
- **docs**: DEPLOYMENT.md says how giong sizes its workers to a CPU limit, with measurements
  of why a fraction is rounded down; what a container's thread and file limits do, and that
  containerd starts containers at 1,024 open files; and how `SIGTERM` reaches process 1.
  llms.txt and AGENTS.md carry the short version.
- **giong-cli**: `giong db up` starts a development PostgreSQL, MySQL or Redis in Docker or
  Podman (the engines the project depends on), with a random password, a free port and a
  labelled volume, and writes `DATABASE_URL` or `REDIS_URL` into `.env` (mode 0600,
  git-ignored). Each checkout gets its own container (package, engine and a short hash of the
  project's path), and a container `.giong/db.json` does not list is refused rather than given
  a guessed password (`GIONG-E5049`). Its containers are recorded in `.giong/processes.json`,
  so `giong dev status` lists them and `giong dev stop` stops them. `giong db new <name>`, `migrate` and `status` apply forward-only SQL files
  from `migrations/` (`NNNN_name.sql`), each PostgreSQL file in one transaction, record a
  SHA-256 checksum per file, refuse a changed applied file (`GIONG-E5043`) and name the line
  that failed (`GIONG-E5044`). `giong db reset --yes` and `down [--volumes]` complete it. A
  `.giong/db.json` entry `giong db up` could not have written (another runtime, another
  checkout's container or volume, an image or names outside the plain forms) is ignored with
  a warning (`GIONG-E5048`), and a new container takes only an official image from the file.
  Docker in Windows-container mode is refused up front with the switch to make
  (`GIONG-E5040`).
- **giong-cli**: `giong env` shows every key of `.env.example`, `.env` and the environment
  with where its value comes from, secrets masked; `giong env check` reports keys with no
  value at the line of `.env.example` that lists them, keys only in `.env`, and lines `.env`
  cannot parse; `giong env init` writes an owner-only, git-ignored `.env`; `giong env get
  <KEY>` prints one value for scripts. A value only the environment sets is shown as set,
  not printed, unless `--reveal` is given.
- **giong-cli**: `giong top` shows a running service's workers, memory, descriptors, tasks
  by spawn line, pools and warnings through giong-mcp, refreshed live, or once with
  `--once`/`--json`; a worker stuck in one task is an error (`GIONG-E5055`).
- **giong-cli**: `giong bench` measures latency at a fixed rate without coordinated omission
  (each request counts from when it was due), at half the measured maximum by default, or
  throughput with `--rate max`. Without a URL it builds the service in release mode and
  starts it with every core. `giong bench --against <ref>` builds that commit in a git
  worktree and alternates the two builds round by round; `--max-regression <percent>` fails
  only when the change is slower in every round of at least three (`GIONG-E5064`). Every
  round goes to a CSV file.
- **giong-cli**: `giong image` builds an OCI image of the service without Docker or a
  Dockerfile: one layer with the release binary, CA certificates and a nonroot user, no
  shell, static with musl when that target is installed. The same source gives the same
  digest. `--load` hands it to Docker or Podman, `--push` to skopeo, crane, Docker or
  Podman. Every `--add` path must resolve inside the project, so a linked folder cannot
  pull in files from elsewhere, and a link goes in only when it points at a file inside the
  project.
- **giong-cli**: `giong db`, `env` and `bench` never read or write `.env`, `.gitignore` or
  their files in `.giong/` through a symbolic link, which a cloned repository could commit.
- **giong-web**: `App::routes()` lists what a built app serves (method, full pattern,
  parameters, catch-all, streaming body limit, middleware count, the line that added the
  route), with `RouteList::to_json()` for tools and `RouteList::live()` for the apps alive
  on the current worker. Made once at `build`; nothing runs on the request path.
- **giong-web**: `middleware::Record`, for development: one `exchange` JSON line per
  answered request with headers and bodies, the input of `giong test record`. Secret
  headers, and query parameters, form fields and JSON keys whose names say secret
  (`password`, `token`, `api_key`, `card`, `cvv`, ...), are written as `[redacted]`;
  `redact_field` and `keep_field` adjust the names. Opt-in; code that does not add it
  pays nothing. A release build has it only with giong-web's new `dev` feature: without
  it the recording code is left out and `Record::new` panics with `GIONG-E1213`.
- **giong-mcp**: a `routes` tool behind the new `web` feature: the routes of the giong-web
  apps the workers serve, workers with the same routes grouped.
- **giong-cli**: `giong new <path> [--template web|grpc|worker] [--db postgres,mysql,redis]
  [--tls]` writes a project that builds and passes its tests from the first minute: one
  worker per core with graceful shutdown and giong-mcp, an end to end test, migrations,
  `.env.example`, a Dockerfile, a GitHub Actions workflow with the database services, and
  fast dev builds (`debug = "line-tables-only"`: on a PostgreSQL, Redis and TLS service a clean
  debug build takes 12.6 s instead of 15.3 s, the target directory 296 MB instead of 640 MB,
  `bench/results/devkit/template-profile/`). `web` is a users API on PostgreSQL or MySQL
  (with Redis as a cache), counters on Redis, or a plain JSON service; `grpc` a service from a
  `.proto` (no `protoc`); `worker` jobs claimed from a table (`FOR UPDATE SKIP LOCKED`, with
  retries), from a Redis list, or on a timer. Every combination is built, linted and tested
  against real servers in CI (`scripts/templates.sh`), and `examples/rest-api` is now the
  `web` template's output. A service listens on `127.0.0.1` unless `LISTEN` says otherwise,
  so in development nobody else on the network reaches it; the Dockerfile sets `0.0.0.0`.
- **giong-cli**: `giong ai init` (also run by `giong new`) writes `AGENTS.md`, `CLAUDE.md`, a
  Cursor rule, the Gióng skill of the release in `.claude/skills/giong/`, and the `giong` MCP
  server in `.mcp.json`. They teach the agent one way to work on the service, like
  `npm run dev`: `giong dev --background` once, edit the code and let it rebuild, `curl` the
  address it prints, `giong dev status` and `giong dev logs` for errors and requests,
  `giong dev stop` at the end, and never `cargo run`, a release build or Docker for it. It
  can run again at any time: it replaces only its own marked block or files and never
  reorders or drops anything else. It never writes through a symbolic link a repository
  commits (`GIONG-E5036`), except `CLAUDE.md` and `AGENTS.md` naming each other.
- **giong-cli**: `giong fix` applies the fixes that need no judgement: the compiler's and
  clippy's machine-applicable suggestions and `giong check`'s own, in the project's files only,
  each whole or not at all, never two that overlap. It refuses a working tree with
  uncommitted changes (`--allow-dirty` to go ahead), and `--dry-run` shows the diff.
- **giong-cli**: `giong test` runs the suite with the variables of `.env`, then again with
  `GIONG_DRIVER=epoll` on Linux (the driver a container without io_uring gets), and reports
  each failure with its driver and its output. A run that takes over 30 minutes
  (`--timeout`) is stopped with every process it started, naming the tests still running;
  cargo and rustc settings in `.env` are left out of the build. `--quick` runs once,
  `--nextest` uses cargo-nextest.
- **giong-cli**: codes `GIONG-E5030` to `GIONG-E5039` and `GIONG-E5080` to `GIONG-E5088`,
  each with a page in `docs/errors/`.
- **giong-cli**: `giong record` turns requests recorded by giong-web's `Record` middleware into
  tests. `list` and `show` read the exchanges in the service's log (`giong dev` keeps it in
  `.giong/dev.log`); `save` writes chosen ones to `tests/recorded/<name>.json` as cases, with
  dates, UUIDs, tokens and ids the service made masked, ids that later requests use captured
  and reused, and secret-named fields, query values and headers (and `Record`'s redacted ones)
  read from `GIONG_RECORD_<NAME>`. `save` refuses, writing nothing, when a value left still
  looks like a card number or a JWT, unless `--keep-secrets` is given. `replay` sends the cases
  in order to the running service and checks each answer (status, `Content-Type`, `Location`,
  body field by field), exit status 1 on a difference, so it runs in CI. Codes `GIONG-E5050`
  and `GIONG-E5065` to `GIONG-E5069`.
- **giong-cli**: `giong dashboard` (and `giong dev --ui`) serves a local page on
  `http://127.0.0.1:7700` for the service `giong dev` runs: build state, the live request log
  with bodies when `Record` is on, routes with curl lines and an OpenAPI download, workers and
  tasks with a one-second profile, connection pools, warnings with their error pages offline,
  a box to send requests, and "save as test". It reads the service's output and giong-mcp, so
  the service runs no extra code; only this machine can open it, its API needs the random token
  in the address giong prints (`/#t=...`), and other web pages cannot use it. Codes
  `GIONG-E5051`, `GIONG-E5053` and `GIONG-E5054`.
- **giong-cli** (new crate, binary `giong`): one command to start, run, check and ship
  services on giong. Every command prints text, or one JSON document with `--json`, and
  every problem it reports carries a `GIONG-E50xx` code with the cause and the fix.
  `giong explain <code>` prints the page of any giong error code offline.
- **giong**: `TcpListener::bind` takes the listening socket that `giong dev` hands down in
  `GIONG_DEV_LISTEN` for the same address, so a service restarted after a rebuild keeps its
  port and no connection is refused between two builds. Without the variable nothing
  changes. The hand-off is compiled only into debug builds and builds with the new `dev`
  feature (`giong dev --release` turns it on for its own builds): a release build has none
  of its code, and refuses to start under `giong dev` with a coded error.
- **giong-cli**: `giong dev` builds and runs the service and, on every save, builds again
  and swaps the new build in once it accepts connections: measured 0 failed requests out of
  102,061 over 100 restarts under constant load (`bench/results/dev-restarts/`). A failed build, or a build that
  stops at start-up, leaves the running one serving. A change to `.env` alone restarts
  without building. It starts the service with `WORKERS=2` on a laptop, `.env`,
  `RUST_BACKTRACE=1` and a giong-mcp socket, and keeps `.giong/dev.json` and
  `.giong/dev.log` for other tools; `--json` prints one event per line. A `LISTEN` of
  `0.0.0.0` or `[::]` is served on loopback with a warning (`GIONG-E5024`) unless `--lan`
  is given, so a service under development is not on the network by accident.
- **giong-cli**: local development as one runner per project. `giong dev --background`
  starts `giong dev` detached from the terminal, waits until the service serves on
  localhost and prints its address (a failed build comes back as findings, and it builds
  again on the next save); `giong dev status` says what runs and how the last build went,
  `--all` across projects; `giong dev logs` prints the service's last lines; `giong dev stop`
  stops it gracefully, and the database container `giong db up` started, data kept. When a
  port is taken, the error names the process that holds it.
- **giong-cli**: `giong check` reports the compiler's errors and warnings, clippy's lints and
  giong's own checks of the source in one report: blocking calls in async code
  (`GIONG-E5006`), listeners bound to a host name (`GIONG-E5007`), `RefCell` borrows held
  across an `.await` (`GIONG-E5008`). Machine-applicable fixes come as edits.
- **giong-cli**: `giong mcp` serves giong's commands as tools to coding agents over MCP on
  standard input and output, each answering with the command's JSON document (`dev status`
  and `dev logs` read; `dev --background` and `dev stop` need `--allow-writes`). The tools only read unless `--allow-writes` is
  given; `db reset`, `db down`, `clean --all`, `env get`, `--reveal` and `image --push` are
  never tools, and every tool carries MCP's read-only, destructive and idempotent hints.
- **giong-cli**: every release attaches the `giong` command prebuilt for Linux (static,
  x86_64 and aarch64), macOS (Apple silicon and Intel) and Windows (x86_64), each with its
  SHA-256. `curl -fsSL https://giong.run/install.sh | sh` (or
  `powershell -c "irm https://giong.run/install.ps1 | iex"` on Windows) installs it in
  `~/.giong/bin` without root, checks the checksum, and builds it with `cargo install`
  where no binary is published.
- **giong**: `giong::ipc`, message channels between two processes on one Linux host, over
  shared memory ([#189](https://github.com/giong-run/Giong/pull/189)). `IpcListener::bind`
  and `ipc::connect` meet on a Unix socket path, hand over a sealed memfd and four
  eventfds, and give each side a `Sender` and a `Receiver`. Messages are bounded (a quarter
  of the capacity), sending waits while the channel is full, and `Receiver::recv` copies
  each message out of the shared memory into a buffer it keeps, so a peer cannot change
  the bytes while they are read; `Receiver::recv_in_place` (`unsafe`) reads them where they
  lie, for a peer the caller trusts ([#319](https://github.com/giong-run/Giong/issues/319)). The listener runs handshakes as tasks of their own, up to 64 at once with 5 seconds each, so a process that connects and sends nothing holds up no other ([#246](https://github.com/giong-run/Giong/issues/246)). Descriptors received in a handshake are close-on-exec, so none leaks into a program the service runs, and a handshake given up while its message arrives closes them ([#286](https://github.com/giong-run/Giong/issues/286)). A process that dies is reported (`GIONG-E0094`), and so is one that corrupts the
  ring (`GIONG-E0091`); the receiving process checks every position and length it reads.
  On a spinning worker (`spin_before_park`), a waiting receiver is watched from the spin
  loop and neither side makes a system call. A sender publishes a burst of messages with
  one store, at the end of the worker's turn or before it waits for an answer. Measured
  between two pinned processes on a 4 vCPU VM against giong's `UnixStream`: round trips
  6.4 times faster with spinning workers (0.90 against 5.75 µs) and 7.8 times without,
  streams of 64-byte messages 1.4 times the rate at 0.7 times the CPU, with `recv`'s copy
  (which costs 3 to 5% at 64 bytes against `recv_in_place`; `bench/results/ipc-giong/`). Codes `GIONG-E0090` to `GIONG-E0095`.
- **giong**: `Builder::precise_timers(true)` makes short timed waits on macOS end on time
  instead of late by the timer slack macOS adds to `kevent`'s timeout (a 2 ms sleep took 2.0
  to 3.8 ms on CI's machines). For waits up to 100 ms the kqueue driver then arms a one-shot
  `EVFILT_TIMER` with `NOTE_CRITICAL` in the same `kevent` call, which the kernel fires on
  time. It is off by default because it costs power: a task sleeping 2 ms in a loop used
  7.05 instead of 5.28 ms of CPU per second, with 411 instead of 348 interrupt wake-ups per
  second. Linux and Windows ignore it ([#281](https://github.com/giong-run/Giong/issues/281)).
- **giong**: child processes, pipes and signals (a 1.x feature).
  `giong::process::Command` (the standard library's builder) with `spawn`, `status` and
  `output`; `Child::wait`, `try_wait`, `wait_with_output`, `signal` and `kill`. A child is
  watched through a pidfd polled on the worker's ring, so waiting needs no thread and no
  `SIGCHLD` handler, and a signal can never reach a process that reused the child's ID; a
  dropped child is reaped (or killed first, with `kill_on_drop`). Piped stdio is
  `PipeReader` / `PipeWriter`, also from `process::pipe()`, and `process::stdin()`,
  `stdout()` and `stderr()` read and write this process's own streams without blocking the
  worker (never made non-blocking, since the parent shares them). Needs Linux 5.3; Linux
  only for now.
- **giong**: `giong::signal::listen(SignalKind)`: any signal a program may handle, as a
  stream that every listener sees, on any thread, on Linux and macOS; it works together with
  `Builder::shutdown_on_signals`. `GIONG-E0016` for the signals that cannot be listened for.
- **giong**: passing open descriptors between processes over Unix sockets:
  `send_with_fds` / `recv_with_fds` on `UnixStream` and the new `UnixDatagram`. A send
  keeps its own copies of the descriptors until the kernel has read them, and a dropped
  receive closes what it received, so nothing leaks and no wrong file is sent. Linux only
  for now.
  `GIONG-E0017` for too many descriptors, none of the bytes to carry them, or a cut-off
  receive. Also `UnixListener::bind_addr`, `UnixStream::connect_addr` (abstract names),
  `peer_cred`, and `AsFd` for every socket.
- **giong**: socket activation: `net::activated_sockets()` takes the sockets systemd passes
  (`LISTEN_FDS`, `LISTEN_FDNAMES`), and `ActivatedSocket::tcp_listener` (and
  `unix_listener`, `udp_socket`, `unix_datagram`) gives each worker its own listener on
  one; `GIONG-E0018` for a second call or the wrong kind of socket. `GIONG-E0019` when a
  child cannot be watched.
- **examples**: `stdio`, a line protocol over stdin and stdout that runs programs and notes
  `SIGHUP`.
- **giong**: request tracing, so that a service can say why a request is slow.
  `Handle::set_request_tracing(true)` makes every worker follow each request from its first
  bytes to the last byte of its answer and split its time into phases: receiving it, its
  handler's own polls, waits for pool connections, database commands and other services
  (`giong::observe::wait`, with `Wait::Pool`, `Wait::Query` and `Wait::Upstream`), the rest
  of the handler's time, and writing the answer. Every task poll of 1 ms or more is noted,
  so that a request that waited while another task held its worker names that task, and the
  route of the request whose handler took the poll. Requests are grouped by route
  (`observe::set_route`, `observe::Route`); `observe::take_requests` returns, per route, the
  number of requests and abandoned ones, latency quantiles to within a quarter, where the time
  of any latency band went (`RouteStats::breakdown`), and the slowest eight in full. The
  numbers are kept on each worker, in buckets of fixed size: nothing is sampled away and
  nothing grows with the load. Protocol crates follow requests with
  `observe::RequestTrace`. Off (the default), it costs one read of a thread-local per
  request and per database command
  ([#181](https://github.com/giong-run/Giong/pull/181)).
- **giong-http**: HTTP/1.1 and HTTP/2 servers follow requests while request tracing is on
  (HTTP/2 from the handler's start to its answer); the client times its requests as
  `Wait::Upstream`.
- **giong-web**: requests are named by their route's method and pattern, such as
  `GET /users/{id}`.
- **giong-postgres**, **giong-mysql**, **giong-redis**: pools time the wait for a connection
  (`Wait::Pool`) and clients time each command (`Wait::Query`).
- **giong-mcp**: a `slow_requests` tool. It traces requests for a while (default 5 s), then
  answers per route: requests, p50, p90, p99 and max, where the time of the slowest requests
  went compared with the faster half, a verdict (a waiting pool, slow queries, a slow
  upstream, the handler's own code, a worker blocked by another route or task, a saturated
  worker, slow clients) with the evidence it rests on, a confidence and a suggested fix, and
  the slowest requests in full. It only proposes: nothing in the service changes.

### Changed

- **giong**: lookups of one name that run on a worker at the same time share one pair of
  queries: when a cached name expires under load, 500 requests that need it send 2 queries,
  not 1,000. A name that does not exist is remembered as missing for its zone's negative
  TTL (the SOA record of the answer, RFC 2308, at most 30 seconds), so a client retrying a
  mistyped host no longer sends two queries per attempt. And once one of the `A` and
  `AAAA` queries has answered with addresses, the other is waited for only 50 ms (or as
  long as the first answer took, if longer): a DNS server that never answers `AAAA`
  queries used to hold the `A` records for the whole timeout, 5 seconds by default, on
  every lookup. Addresses of one family found that way are cached for at most 30 seconds.
  Fixes [#265](https://github.com/giong-run/Giong/issues/265).

### Fixed

- **giong**: on Windows, the resolver's query sockets bind their port exclusively
  (`SO_EXCLUSIVEADDRUSE`). Before, another socket of any process could bind the same port
  on a more specific address, such as `127.0.0.1`, and take the answers sent to it: the
  lookup then waited out its timeout, or lost one address family.
- **giong**: on io_uring, peers that keep sending to tasks that stopped reading (an HTTP client
  that pipelines requests and never reads the answers) no longer make each connection hold
  about half a megabyte of heap. Once more than the receive pool's size waits on the heap,
  stream receives take one buffer per read until half of that is gone, and the rest waits in
  the socket under TCP flow control. 128 such connections held 57 MB; now 16 MB
  ([#322](https://github.com/giong-run/Giong/issues/322)). Those one-buffer receives, and
  the ones a large giong-http request body uses, take a whole buffer from the pool, never a
  piece of the packed buffer ring (Linux 6.12 and newer): with kernel TLS on Linux 7.0 a
  single-shot receive there could report a buffer full while the kernel kept it, and two
  receives then wrote into the same buffer. That is what took this change out of 1.4.1.
- **giong**: dropping a `TcpListener` whose descriptor was lent out (`as_fd`, `as_raw_fd`)
  no longer shuts the socket down for every copy of it: a listener passed to another
  process, or duplicated, keeps listening.

### Security

- **giong-cli**: `giong openapi --out` refuses a symbolic link at the file or at a folder
  between it and the project, as `giong record save` does, so a repository that commits
  `docs -> ~/.config` cannot have the document written outside the project
  ([#397](https://github.com/giong-run/Giong/issues/397)).

## [1.4.2] - 2026-11-24

Faster requests and the rest of the fixes from the review of 1.4.0, with nothing new to
learn. A client request over HTTP/1.1 or HTTP/2 costs about a quarter fewer CPU instructions,
a giong-web request 13% fewer, a gRPC unary call 22% fewer and an HTTP/3 request 6.6% fewer,
and giong-quic no longer slows a busy connection for every idle one beside it. On Windows, a
TCP write to a peer that stopped reading now waits for it instead of handing the kernel the
whole buffer, timers fire within a millisecond or two instead of 15.6 ms late, and a waiting
UDP receive holds no buffer. At `max_connections`, giong-http closes the connection idle
longest for a new client instead of leaving it in the listen queue. Database pools no longer
open a connection attempt for every call while their server is down, and giong-mysql takes
turns at `max_prepared_stmt_count` instead of failing. A second Ctrl+C or SIGTERM now ends a
process whose shutdown hangs. No API is removed or changed.

### Changed

- **giong-http**: the client no longer copies a request, body included, every time it sends
  it over HTTP/1.1 (kept in case a closed keep-alive connection makes it send the request
  again): the request is lent to the connection and handed back whole. 200 uploads of 1 MiB
  to a giong-http server in one process ran 86.0 million instructions before and 55.0
  million after (callgrind), and each upload allocates 1 MiB less.
- **giong-mysql**, **giong-postgres**: fewer allocations per statement. A request
  waited for by one task keeps its waker without a vector; giong-mysql no longer copies
  the column definitions that every run of a prepared statement sends again when they
  match the last run's, and giong-postgres reads what it needs of the command tag
  instead of keeping a copy. Measured with `bench/instr` (a query with one parameter
  and one row against a fake server): giong-mysql 27 to 23 allocations and 14,129 to
  13,711 instructions per query (2.96% fewer) on io_uring, 14,744 to 14,326 on epoll;
  giong-postgres 16 to 14 allocations, instructions unchanged (10,249 to 10,241).
  Both counts include the fake server's own allocations.
- **giong-http**: at `Server::max_connections`, the server closes the connection that has been
  idle longest (HTTP/1.1 between requests, HTTP/2 with no request open) when a new client
  arrives, as nginx does with keep-alive connections, instead of leaving the new client in the
  listen queue until a connection closes on its own, up to `idle_timeout` later. A client, or
  many browsers, holding the limit in idle keep-alive connections no longer locks every new
  client out. A connection receiving or answering a request is never closed for this, nor an
  HTTP/1.1 connection that has not sent its first request yet, nor one whose next request has
  already arrived. On Linux and macOS; on Windows the server still waits. It costs an idle
  connection 16 to 32 bytes and a request under 1% more CPU instructions (`bench/instr`).
  Fixes [#266](https://github.com/giong-run/Giong/issues/266).
- **giong-grpc**: a unary call costs 22% fewer CPU instructions, client and server counted
  together (88,317 to 68,941 on one worker over loopback). The client no longer copies the
  request and response futures each time it awaits them nor boxes the wait for each message,
  formats the `grpc-timeout` value and the URL without `format!`, and lowercases metadata
  names only when they are not lowercase already; the server reads the call's header fields
  in one pass instead of one per field it looks for, and writes the status into the trailers
  without formatting the code or copying the field names.
- **giong-http**: the HTTP/2 client decodes header blocks into a buffer it keeps between
  blocks (one exact allocation for a response head, none for trailers), reuses its write
  buffer, and hands the response its header positions instead of a copy; a buffered response
  keeps its URL inside the request description instead of a second string. `bench/instr`,
  io_uring: `h2` 31,631 to 30,231 instructions and 29 to 22 allocations per request,
  `h2-streams` 253,593 to 241,317, `http1-client` 22,570 to 22,260, `https` 34,649 to 34,337.
  `Request::header` compares names as bytes, without a UTF-8 check of each one.
- **giong-http**: an HTTP/3 request costs 6.6% fewer CPU instructions, client and server
  counted together (114,971 to 107,418 for a small GET on one worker over loopback). QPACK
  finds the static entries of a field name with one `match` instead of a binary search that
  compared about a dozen names per field, and the Huffman code of HPACK and QPACK encodes
  32 bits at a time into the bytes it reserved, computing the coded length once instead of
  twice (39% fewer instructions), and decodes without a branch per four bits (14% fewer).
- **giong-http**: a request from the client to the server costs a quarter fewer CPU
  instructions, both ends counted, over HTTP/1.1 and HTTP/2 (`bench/instr`, io_uring:
  `http1-client` 30,851 to 22,570, `h2` 43,481 to 31,631, `h2-streams` 372,328 to 253,593,
  `https` 42,927 to 34,649; heap allocations per request 33 to 13 over HTTP/1.1 and 48 to 29
  over HTTP/2). The client no longer formats the URL and the `Host` header with `format!` for
  every request (four times each), and looks the route's pool up once instead of twice; the
  HPACK encoder finds a name in the static table with one `match` instead of comparing it with
  all 61 entries; the HTTP/2 and HTTP/3 servers read a response's header fields without a
  UTF-8 check and substring searches; the HTTP/2 client keys its streams with a cheap hash of
  the ids it picks itself instead of SipHash; header names are checked against a table; and a
  response's first header field is written into a buffer allocated once instead of grown three
  times. The HTTP/1.1 server alone costs 8% less (`http1` 9,421 to 8,642, heap allocations per
  request 3 to 1), and a giong-web route 5% less (`web` 13,414 to 12,711, allocations 5 to 3).
- **giong-web**: a request costs about 8% fewer instructions (the `web` case of `bench/instr`:
  12,711 to 11,596 on io_uring, 13,571 to 12,459 on epoll; 7.7% fewer with two middleware,
  measured before the HTTP/1.1 header change above). `Req` is 328 bytes instead of 416 (the
  first four path parameters are kept inline, more on the heap), `Next::run` starts the next
  middleware or the handler without an async layer of its own, which each moved the request,
  and a path parameter is cut from the request target without finding the path again. Routes
  find `/` with a byte search. ([#331](https://github.com/giong-run/Giong/issues/331)).
- **giong-http**: `Request::path` and `Request::query` find the path and the query with a
  byte search, and look for a scheme and host only in a target that does not start with
  `/` ([#331](https://github.com/giong-run/Giong/issues/331)).
- **giong-quic**: an endpoint finds the connections whose timers are due in a heap, instead
  of asking every connection it holds for its next deadline twice at each wake of its
  driver. A busy connection no longer pays for the idle ones next to it: with one worker
  holding a server and a client endpoint, a stream round trip took 16 µs of CPU with no
  other connection, 104 µs with 1,000 idle ones, 513 µs with 3,000 and 3.5 ms with 10,000;
  it now takes 11–13 µs in all four cases. HTTP/3 in giong-http runs on it
  ([#264](https://github.com/giong-run/Giong/issues/264)).

### Fixed

- **giong-http**: the HTTP/1.1 client returns the answer a server sent before it read the
  whole request body, such as a 413 or a 401 followed by a close, instead of
  `GIONG-E1106` "sending the request failed", where the system kept that answer readable
  after the server's reset (Linux does; Windows and some BSD timings discard it). It
  already did so for streamed bodies; a buffered body now gets the same. A 408 on a
  kept-alive connection is still taken as the server closing it while idle, and a safe
  request is sent again on a new connection
  ([#232](https://github.com/giong-run/Giong/issues/232)).
- **giong-http**: a client error for a request not sent again on a reused connection
  ("the connection had been used before...") names its code and link once, and keeps its
  `io::Error` source, so `io::Error::from(e).kind()` is `ConnectionReset` again when the
  server reset the connection ([#235](https://github.com/giong-run/Giong/issues/235)).
- **giong**: 64 file operations that never return on blocking threads (opens
  of FIFOs with no writer, calls on a hung network filesystem; every file operation on the
  epoll and kqueue drivers runs there) no longer hold up every other
  file operation of the process. When every blocking thread is busy and none finishes for
  100 ms, the pool grows (at most doubling per 100 ms), up to 512 threads
  ([#260](https://github.com/giong-run/Giong/issues/260)).
- **giong-mysql**: a burst of distinct statements at the server's `max_prepared_stmt_count`
  no longer fails. Once a connection hits the limit (error 1461), its prepares take turns:
  each closes the statements nobody is using and tries again, with a short pause, until
  no prepare on the connection has succeeded for a second. Before, each prepare tried
  only once more, and 2,482 of 3,000 concurrent tasks over 41 statements failed against
  a limit of 8 ([#242](https://github.com/giong-run/Giong/issues/242)).
- **giong-postgres**, **giong-mysql**, **giong-redis**: a pool no longer opens a connection
  attempt for every call while its server is down. After a failed attempt, the pool
  opens one connection at a time until one succeeds, and tasks that waited through a
  failed attempt, with no connection open to wait for, get its error at once. With no
  connection open, calls after a failure also get its error at once for a pause of 10 ms
  that doubles with each failure in a row up to 1 s, less a random part of up to half.
  Measured against a closed port with a pool of 4: 64 tasks calling for 300 ms make 6
  attempts for about 9,600 calls in each crate, where every call made its own attempt
  before (9,004 of 9,004 with MySQL); one task calling every millisecond for 400 ms makes
  6 attempts for 200 calls, where it made 200. The error is the server's own, as before,
  and the first success clears the state ([#247](https://github.com/giong-run/Giong/issues/247)).
- **giong**: `Handle::pulse` no longer reports more idle time between two readings than passed
  between them. A reading taken while a worker had read the clock for its sleep, but not yet
  published it, missed the sleep, and the next reading then counted the sleep from before the
  first one ([#320](https://github.com/giong-run/Giong/issues/320)).
- **giong**: sources registered with `observe::register` that were dropped no longer stay
  in the worker's list (holding their allocation) until a `snapshot()`: registering drops
  them whenever the list has doubled. Every database pool registers one
  ([#249](https://github.com/giong-run/Giong/issues/249)).
- **giong**: a worker thread that panics while it starts now fails `Runtime::run` at once,
  with that panic, before any worker runs; the runtime used to run on the other workers and
  raise the panic only when it ended ([#250](https://github.com/giong-run/Giong/issues/250)).
- **giong**: CPU pinning reads and sets the affinity with a mask sized to the machine, so
  it keeps a container's CPU set and no longer panics a worker on machines with more than
  1024 possible CPUs ([#251](https://github.com/giong-run/Giong/issues/251)).
- **giong**: a task whose future panics while it is dropped after finishing now reports
  `JoinError::Panic`, not `JoinError::Cancelled`
  ([#252](https://github.com/giong-run/Giong/issues/252)).
- **giong**: with `Builder::shutdown_on_signals(true)`, a second SIGINT or SIGTERM now ends
  the process at once, as it would with no handler; every signal after the first used to be
  ignored, so a shutdown that hung could be stopped only with `kill -9`. A signal within
  250 ms of the first counts as the same request, since wrappers such as cargo-watch
  forward the Ctrl-C their process group also got
  ([#271](https://github.com/giong-run/Giong/issues/271)).
- **giong-web**: `RequestId` no longer gives the same id on two threads. The middle part of
  an id was the worker index, which two runtimes in one process share (each has a worker
  0) and which every thread off a worker shared as `ffff`, with counters that all started
  at 1: 8 plain threads and 4 one-worker runtimes made 2 distinct ids out of 12. The
  second half of an id now counts the process's ids, each thread reserving 65,536 numbers
  at a time, so no two ids of one process repeat; the format is unchanged
  ([#295](https://github.com/giong-run/Giong/issues/295)).
- **giong** (Windows): a socket dropped while the driver was busy is closed at the next
  turn of the event loop, as on the other platforms. It could stay open, keeping a
  listener's port and leaving the peer without an end of stream, until some other close or
  cancel was deferred, and was never closed if a runtime ended first
  ([#289](https://github.com/giong-run/Giong/issues/289)).
- **giong**: on Windows, with `Builder::shutdown_on_signals(true)`, a second Ctrl+C or
  Ctrl+Break now ends the process at once, as it would with no handler; every event after
  the first used to be swallowed, so a shutdown that hung could not be stopped from the
  console. An event within 250 ms of the first, such as the same press passed on by a
  wrapper, still counts as the first ([#274](https://github.com/giong-run/Giong/issues/274)).
- **giong**: on Windows a TCP write to a peer that has stopped reading now waits for it, as
  on Linux and macOS. One overlapped send was handed the whole buffer, and Windows takes
  such a send whole while the socket's buffer has room: a 512 MiB `write_all` to a stalled
  peer ended at once, the kernel held every byte, and a write timeout counting from the last
  progress could never fire. Stream sends now go a megabyte at a time (#360).
- **giong-http**: once an HTTP/2 client has closed its side of the connection, an answer
  its flow control holds back is reset at once, instead of after `write_timeout` (30 s by
  default): the client can no longer open the window. The handler and the bytes it held
  are freed, and a graceful shutdown no longer waits for such a connection
  ([#263](https://github.com/giong-run/Giong/issues/263)).
- **giong-http**: an HTTP/2 client that opens many streams before it has the server's
  SETTINGS is no longer cut off. Until then it cannot know `max_concurrent_streams`
  (RFC 9113, section 6.5.2): the streams past the limit are still refused, but the
  refusals count as frames that do no work instead of resets, so 1,000 streams in a first
  flight get 900 refusals and 100 answers instead of `GOAWAY` `GIONG-E1116` after 201.
  Opening past the limit after the SETTINGS acknowledgement still counts as before. A
  client that has not acknowledged the server's SETTINGS within 10 seconds now gets
  `GOAWAY` `SETTINGS_TIMEOUT` (section 6.5.3), so none can keep the more lenient
  accounting ([#234](https://github.com/giong-run/Giong/issues/234)).
- **giong-http**: the HTTP/3 client accepts at most 32 informational (1xx) responses before
  the final one, as its HTTP/1.1 and HTTP/2 clients do; a server that sends only 1xx
  answers now fails the request as a protocol error at once, instead of holding it until
  the request timeout.
- **giong**: on Windows, timers no longer fire up to 15.6 ms late. The completion port's own
  timeout ends on the system's clock tick, so a 1 ms sleep took 15.6 ms; the driver now
  ends its wait with a high-resolution waitable timer reported to the port
  (`NtAssociateWaitCompletionPacket`), and a 1 ms sleep takes about 1 to 2 ms. Where Windows
  lacks those calls (before Windows 10 1803, or under Wine), the driver keeps the
  millisecond timeout.
- **giong**: On Windows a UDP receive that waits for a datagram no longer holds a receive
  buffer: it waits with a zero-byte peek and reads into a pool buffer only once the
  datagram has arrived, as on Linux and macOS. 1000 idle sockets with 64 KiB buffers no
  longer commit about 62 MiB
  ([#238](https://github.com/giong-run/Giong/issues/238)).

## [1.4.1] - 2026-11-23

Security fixes and serious bugs from a review of 1.4.0, and nothing new to learn. giong-http
closes request smuggling after a 2xx to `CONNECT` and refuses malformed `Host` headers. A peer
can no longer make a server hold memory it never reads through giong-quic's forwarded datagrams
and DATAGRAM frames or a shared UDP port on Windows, and a forged datagram can no longer stop
the Windows port dispatch. In the database clients, a password is no longer quoted in errors,
SQL can no longer slip in through a MySQL session variable or a versioned comment, and a late
cancel can no longer stop another task's query. giong also builds on musl, starts under gVisor,
and fires timers at their deadline instead of up to a millisecond late. No API is removed or
changed; a few inputs that were accepted by mistake are now refused, as each entry says.

### Added

- **giong**: `GIONG-E0020` (`Code::ThreadLimit`): when the kernel refuses a worker thread
  with `EAGAIN`, `Runtime::run` says which one could not be started and why (a container's
  PID limit or `RLIMIT_NPROC`), with the container's `pids.max`, instead of a bare "Resource
  temporarily unavailable". Other errors (`ENOMEM`, say) are returned as they are.

### Fixed

- **giong**: workers that bind the same TCP or UDP port start under gVisor (GKE Sandbox,
  sandboxes that run code for AI agents). gVisor records `SO_REUSEPORT` when a socket binds,
  not when the next one does as Linux does, so every bind after the first failed with
  `AddrInUse` and a server with several workers did not start. giong now finds out once
  per process which way the system works, and on gVisor binds the socket that stays with
  `SO_REUSEPORT` from the start, after checking the port with a socket bound without it.
  Nothing changes on Linux.
- **giong**: under gVisor with its optional io_uring (`runsc --iouring`), which refuses
  giong's rings with `EINVAL`, falling back to epoll gives `GIONG-E0001` as the reason
  instead of a bare "Invalid argument".
- **giong**: the `GIONG-E0010` message names `DriverKind::IoUring` instead of
  `crate::DriverKind::IoUring`.
- **giong-postgres**, **giong-mysql**: a connection URL whose password holds an unescaped
  `/` or `?` no longer has a piece of the password quoted in the error (as the port, a
  parameter or the database name), and no longer reads as a host named after the user
  with the rest of the password as the database name (`postgres://app:12/34@db/x`
  connected to `app:12` and sent `34@db/x` as the database). Such a URL is refused with
  a message that quotes none of it and says to percent-encode the password, as
  giong-redis already did. An `@` in a URL's database name is now refused the same way;
  write it as `%40`
  ([#313](https://github.com/giong-run/Giong/issues/313)).
- **giong**: a task receiving from an `mpsc` channel that another thread or worker keeps
  fed now yields to the rest of its worker after 128 values that were ready at once, as
  socket operations do; it used to hold the worker for as long as values kept coming, so
  a 10 ms timer on the same worker could fire 400 ms late. The first poll of a bounded
  `send` that finds room counts the same way
  ([#227](https://github.com/giong-run/Giong/issues/227)).
- **giong**: builds for musl (`x86_64-unknown-linux-musl`: Alpine and static Linux
  binaries) again, where `recvmmsg` and `sendmmsg` take an unsigned `flags`. On musl,
  `UdpSocket::send_to_with` with more than one option (a source address and ECN, say) no
  longer fails with `EINVAL`, and a receive with several control messages (GRO, ECN, the
  local address) reads all of them: control messages are aligned the kernel's way, to a
  `long`, not to musl's 4-byte `cmsghdr`. giong-quic's servers bound to `0.0.0.0` answer
  on Alpine. CI now lints every crate for musl and runs the tests on it, on the runner and
  in an Alpine container.
- **giong-mysql**: a `CancelToken` taken from a pooled connection (`Pool::get`) stops working
  once the connection goes back to the pool: `cancel()` then fails with `ErrorKind::Closed`
  (`GIONG-E3108`) and sends nothing. A connection that goes back while a `cancel()` from
  its time with the task is still on its way is closed rather than lent to another task.
  Before, a late `cancel()`, as from a watchdog timer, ran `KILL QUERY` on whatever the
  connection ran then, a statement of another task
  ([#237](https://github.com/giong-run/Giong/issues/237)).
- **giong-mysql**: a `Config::session_variable` value must be one SQL expression. A value
  with a `,` outside quotes and parentheses, a `;`, a comment or a backslash is refused when
  connecting: `"'', autocommit = 0"` used to turn off autocommit, which the pool relies on,
  past the check that refuses the variables giong-mysql sets itself
  ([#329](https://github.com/giong-run/Giong/issues/329)).
- **giong-mysql**: the pool's own methods (`query`, `execute` and the like) refuse `CALL`,
  as they refuse `SET` and `BEGIN`: a stored procedure may change the session, start a
  transaction or take a lock without the server saying so, and the statements of other
  tasks sharing the connection would run in it. Call procedures on a connection from
  `pool.get()` ([#287](https://github.com/giong-run/Giong/issues/287)).
- **giong-mysql**: statements inside versioned comments (`/*!40101 SET NAMES latin1 */`,
  MariaDB's `/*M!...*/`), which the server runs as SQL and dump tools write, are now
  refused on a pool's shared connections like the same statements written plainly. Before,
  the check skipped them as comments, and statements of other tasks pipelined behind one
  ran in the changed session until the reset
  ([#248](https://github.com/giong-run/Giong/issues/248)).
- **giong-postgres**: a pooled connection that goes back to its pool while a `cancel()` from
  its time with the task is still on its way is closed rather than lent to another task,
  whose statement the request would have cancelled. The token's check that the connection
  is still out came before the round trip that sends the request
  ([#283](https://github.com/giong-run/Giong/issues/283)).
- **giong**: a timer armed right after another one fired (the usual
  `loop { sleep(d).await; ... }`) no longer ends a whole millisecond late: a 1 ms sleep took
  2 ms and a 10 ms one 11 ms, because every deadline was rounded up to the next millisecond
  tick. The timing wheel now keeps each timer's exact deadline and the worker sleeps until
  it: a 1 ms sleep takes about 1.04 ms on io_uring and 1.08 ms on epoll, a 10 ms one about
  10.04 ms ([#228](https://github.com/giong-run/Giong/issues/228)).
- **giong**: on the epoll and kqueue drivers, a task waiting on a `UdpSocket` is woken when
  another task's receive takes several datagrams from the socket at once. It used to stay
  asleep with a datagram queued for it until the next datagram arrived or its timeout fired
  ([#332](https://github.com/giong-run/Giong/issues/332)).
- **giong-http**: on HTTP/1.1, `Server::write_timeout` counts from the last progress of a
  write, as on HTTP/2 and HTTP/3, instead of from its start. A response that took longer
  than the timeout to send in all (a 64 MiB body to a client reading at 8 MB/s, with the
  default 30 s) was cut in the middle; it now goes out whole while the client keeps reading.
  A client that stops reading still loses the connection one timeout after the last
  progress. Fixes [#328](https://github.com/giong-run/Giong/issues/328).

### Security

- **giong-web**: on Windows, `Req::param` also refuses a path parameter whose name ends in
  `.` or a space, which Windows drops, so that `a/.env.` or `secret.txt ` opened `a/.env`
  or `secret.txt` past a handler's own checks on the name (and `a/...` opened `a`); a name
  with `~` and a digit before its extension, which Windows may read as the short 8.3 name
  of another file (`SECRE~1.TXT` for `secret-keys.txt`), past the same checks; and the
  device names `COM0`, `LPT0` and those with superscript digits (`COM¹`, `LPT²`...). None
  of these let a value leave the directory. A value with a `:`, such as a time or a URN,
  is refused on Windows since the fix for drives and streams: read it with
  `Req::param_raw` ([#243](https://github.com/giong-run/Giong/pull/243) review).
- **giong**: on Windows, a forged datagram can no longer stop the thread that hands out the
  connections or datagrams of an address several workers share. Before, any datagram that
  reached its wake socket ended the thread for good, so the shared port stopped taking
  connections; another local program could forge one. Only a real stop ends the thread now
  ([#316](https://github.com/giong-run/Giong/issues/316)).
- **giong**: on Windows, the datagrams waiting for one socket of a UDP port that several
  workers share are now bounded by bytes (4 MiB) as well as by count. 4096 datagrams of up to
  64 KiB each could hold 256 MiB for a slow worker, and a full inbox no longer allocates a
  copy of each datagram it drops ([#324](https://github.com/giong-run/Giong/issues/324)).
- **giong-http**: over HTTP/1.1, a 2xx answer to `CONNECT` now closes the connection. The
  client and every proxy on the way take what follows such an answer for a tunnel, which the
  server has none of. A proxy in front that passes `CONNECT` on could then be made to forward
  requests it never looked at, which the server read and answered
  ([#343](https://github.com/giong-run/Giong/issues/343)).
- **giong-http**: the server answers 400 to a `Host` header that is not a host and a port
  (`user@example.com`, `a/b`, `[::1]evil.com`, a raw non-ASCII name), as RFC 9112 requires,
  and checks `:authority` and the `host` field of HTTP/2 and HTTP/3 requests the same way;
  a request target with a fragment (`/a#b`) is refused too. A proxy in front and a handler
  that builds URLs from `Host` could otherwise read two different hosts or paths
  ([#318](https://github.com/giong-run/Giong/issues/318)).
- **giong-quic**: the datagrams a server worker passes to the worker that owns their
  connection are bounded in bytes (4 MiB per worker) as well as in number. A receive with
  GRO is up to 64 KiB, so a worker that fell behind could hold 64 MiB, and the connection
  IDs that steer a datagram are plaintext, so anyone could aim a flood at one worker. A
  datagram past the bound is dropped before it is copied, and a passed datagram is now
  copied once instead of twice. Fixes [#326](https://github.com/giong-run/Giong/issues/326).
- **giong-quic**: connections no longer offer QUIC DATAGRAM frames (RFC 9221), which
  giong-quic has no API to read. A peer could park up to 1.25 MB of them on every
  connection, and each one held the whole packet it came in. One HTTP/3 client sending a
  one-byte datagram per padded packet made the server hold over 40 MB. A DATAGRAM frame
  now closes the connection with `PROTOCOL_VIOLATION`
  ([#341](https://github.com/giong-run/Giong/issues/341)).

## [1.4.0] - 2026-11-22

Windows: giong runs on Windows through a completion-port driver, with TCP, UDP, files,
timers, DNS and signals, tested on Windows Server 2022 and 2025 with soaks of up to two and a
half hours. The other crates come to Windows later. Three security fixes: path parameters in
giong-web on Windows, the cost of an HTTP/2 SETTINGS frame, and the memory an HTTP/3
connection could make the server hold. Documentation gets a site of its own on giong.run, a
best-practices guide and a skill for coding agents. Nothing is removed or changed in
meaning, and upgrading from 1.3 needs no code changes.

### Added

- **Documentation**: [docs/BEST_PRACTICES.md](docs/BEST_PRACTICES.md), how to build, deploy
  and test a service on giong, each rule with its reason; a skill for coding agents,
  [skills/giong](skills/giong/SKILL.md); and [docs/BENCHMARKS.md](docs/BENCHMARKS.md), every
  benchmark table, moved out of the README. giong.run has a page for every crate and guide,
  each also as Markdown, with "Copy for agent" and "Copy prompt" buttons, and serves the
  skill as a zip with the release's documentation
  ([#212](https://github.com/giong-run/Giong/pull/212)).
- **Benchmarks**: build time, disk and binary size of a small service on giong-web against
  axum with tower-http (`bench/build.sh`, [docs/BENCHMARKS.md](docs/BENCHMARKS.md#build-time-and-size)):
  22 crates against 83, a clean debug build in 7.4 s against 18.8 s, a stripped binary of
  1.45 MB against 3.60 MB.
- **giong**: Windows support. The runtime, TCP, UDP, files, timers, DNS and signals run on
  Windows through a completion-port driver (tested on Windows Server 2022 and 2025),
  `DriverKind::Iocp` (`GIONG_DRIVER=iocp`), the only driver there. Listeners and UDP
  sockets of one address on several workers share one socket, as Windows has no
  `SO_REUSEPORT`: a thread hands connections round to the listeners and datagrams to the
  sockets by the sender's address. Files are read and written overlapped through the port,
  other file operations and consoles go to the blocking threads, and the DNS configuration
  comes from the network adapters. `Builder::shutdown_on_signals` listens for Ctrl+C,
  Ctrl+Break, console close, log-off and shutdown. Not yet on Windows: Unix sockets,
  `unstable-udp-offload` (a compile error), system trust roots, more than 64 CPUs, and the
  crates other than giong ([#174](https://github.com/giong-run/Giong/pull/174)).

### Changed

- **Roadmap**: the developer kit (the `giong` command) in 1.5.0, then 1.5.x (deep debugging
  on every platform, then every number measured again on bare metal), and 1.6 and 1.7 as
  proposed milestones. giong.run's home page shows each crate head to head with the Tokio
  crate it replaces, with the losses next to the wins, the build numbers and what comes
  next; the roadmap page draws every milestone on one track, gives each one ahead a card,
  and no longer calls a milestone shipped before its release is out. Every other page
  follows: big measured numbers at the top of the crates, benchmarks and releases pages,
  the head-to-head table and the build numbers on the benchmarks page, each crate's
  result against the crate it replaces on the crates page, and a 404 page of its own.

### Security

- **giong-web**: on Windows, `Req::param` refuses path parameters that `Path::join` there would
  take out of the directory: `..\` and `.\` segments (`%5C`), a `\` in a one-segment parameter,
  values that start with `\` or `\\server` (UNC), a `:` (`C:\windows`, `C:x`, `file:stream`),
  `.` or `..` followed by spaces, and device names (`CON`, `NUL`, `COM1`, `nul.txt`...). Before,
  only `/` counted as a separator, so `GET /files/..%5C..%5Cwindows%5Cwin.ini` passed the check
  that documents a catch-all as safe to join to a directory. Nothing changes on Linux and
  macOS, where these are ordinary file names.
- **giong-http**: an HTTP/2 SETTINGS frame moves the stream windows once, by the last
  `SETTINGS_INITIAL_WINDOW_SIZE` it holds, instead of once per value. A frame of the largest
  default size holds 2,730 of them: with 100 streams open, a client made each frame cost
  273,000 stream updates, about 2 seconds of a worker per connection for the frames the flood
  limit lets through. The check that no window passes 2^31-1 still takes the largest value in
  the frame, as processing the values in order would
  ([#233](https://github.com/giong-run/Giong/issues/233)).
- **giong-http**: `Server::serve_h3` (`unstable-http3`) bounds the response bytes a
  connection holds that the client has not taken, as HTTP/2 does: handlers wait once a
  connection holds the larger of `max_body_size` and 1 MiB. A client that asked for many
  large answers on one connection and gave no flow-control credit made the server hold
  them all until the write timeout: 100 answers of 10 MB on one connection took the
  server from 4 to 959 MiB, now 24 MiB
  ([#231](https://github.com/giong-run/Giong/issues/231)).

## [1.3.0] - 2026-11-22

HTTP/3: a new crate, giong-quic, carries QUIC on giong's own UDP sockets, and giong-http
serves and requests HTTP/3 behind the `unstable-http3` feature, on Linux and macOS. Both
features are off by default and may still change before they are stabilised; the default
build is unchanged. giong-quic, and with it `unstable-http3`, needs Rust 1.85: the QUIC
engine underneath, quinn-proto, needs it from the release that fixes a remote memory
exhaustion (GHSA-4w2j-m93h-cj5j) on. Every other crate and feature still builds with Rust
1.80. Nothing is removed or changed in meaning, and upgrading from 1.2 needs no code
changes.

### Added

- **giong**: UDP offloads behind the `unstable-udp-offload` feature: GSO and per-datagram
  options (source address, ECN) through `UdpSocket::send_segments_to`, `send_to_with` and
  `SendOptions`; GRO, ECN and the local address on receive through `set_gro`,
  `set_recv_ecn`, `set_recv_local_addr` and `Datagram::segments`, `ecn` and `local_ip`.
  GSO and GRO are Linux only: elsewhere `set_gro(true)` and a segmented send return an
  error, and `gso_supported` says no. Off by default, at no cost to the default build
  ([#172](https://github.com/giong-run/Giong/pull/172)).
- **giong-quic**: a new crate, QUIC (RFC 9000) on giong: per-worker endpoints whose
  connection IDs name their worker, so datagrams that reach the wrong worker are passed on;
  bidirectional and unidirectional streams, 0-RTT, Retry under load, stateless resets and
  address validation tokens shared by every worker of a configuration
  ([#172](https://github.com/giong-run/Giong/pull/172)).
- **giong-http**: HTTP/3 (RFC 9114) behind the `unstable-http3` feature: `Server::serve_h3`,
  and a client that follows `Alt-Svc`, sends 0-RTT only for requests that are safe to replay,
  and falls back to the next address when one does not answer. Trailer fields travel both
  ways as over HTTP/2; a streamed request body goes over HTTP/1.1 or HTTP/2, and is refused
  by a client with `http3_prior_knowledge`; `Client::preconnect` opens the QUIC connection
  ([#172](https://github.com/giong-run/Giong/pull/172)).

## [1.2.0] - 2026-11-22

macOS support: a kqueue driver, tested on macOS 15 and macOS 26 on Apple Silicon (Intel Macs
and macOS 14 or older are not tested), with the whole test suite, ThreadSanitizer and 2-hour
soaks passing there. A stream write or connect that meets `ENOBUFS` on macOS now waits for
buffers instead of failing at once. Nothing changes on Linux, nothing is removed or changed in
meaning, and upgrading from 1.1 needs no code changes.

### Added

- **giong**: on macOS, a stream write or connect that gets `ENOBUFS` (no network buffer
  for the call) waits for buffers, as it would on Linux, instead of failing at once: it is
  tried again after 1 ms, then 2, 4, 8, 16 and every 32 ms, for at most 2 s, while the
  worker runs its other tasks. A connect whose new socket could not be made for want of
  buffers makes it again, one the shortage broke after it began starts over on a new
  socket, and TLS streams wait the same way. After 2 s the error is the new
  `GIONG-E0028` (`Code::NetworkBuffersExhausted`, kind `OutOfMemory`), with the kernel's
  error as its source. Datagram sends keep the kernel's `ENOBUFS`. Nothing changes on
  Linux ([#205](https://github.com/giong-run/Giong/pull/205)).
- **giong**: macOS support: a kqueue driver for the readiness loop (`DriverKind::Kqueue`,
  chosen by default on macOS), with each worker woken through an `EVFILT_USER` event of
  its own queue. The workers of a TCP or UDP address share one socket, bound without
  `SO_REUSEPORT`, so no other process can take the port. Every socket has `SO_NOSIGPIPE`;
  streams are non-blocking from the start (macOS waits in a send to a full socket even with
  `MSG_DONTWAIT`); UDP sockets that giong binds take datagrams of every length UDP allows.
  The whole test suite passes on macOS 15 and macOS 26 (Apple Silicon), as do
  ThreadSanitizer and the soak tests. What still differs from Linux is listed in
  `docs/design/portability.md` ([#173](https://github.com/giong-run/Giong/pull/173)).
- **giong**: the portability layer under the drivers (`src/sys/`, one `Poller` trait for
  epoll and kqueue, a wake-up per driver), on which the macOS and Windows drivers are
  built; no change on Linux ([#173](https://github.com/giong-run/Giong/pull/173)).
- **giong**: `ResolverConfig::system` reads the resolver macOS writes to
  `/etc/resolv.conf` ([#173](https://github.com/giong-run/Giong/pull/173)).
- **giong-tls**: `TlsConnector::with_system_roots` reads the keychain's trust settings on
  macOS ([#173](https://github.com/giong-run/Giong/pull/173)).
- **giong-http**: `Server::min_free_memory` reads the kernel's free and inactive pages on
  macOS ([#173](https://github.com/giong-run/Giong/pull/173)).
- **giong-mcp**: process figures come from `proc_pidinfo` on macOS
  ([#173](https://github.com/giong-run/Giong/pull/173)).

### Fixed

- **giong**: `Builder::build` refuses a driver the operating system does not have:
  io_uring with `GIONG-E0001`, the others with `GIONG-E0004`, whether named through
  `Builder::driver` or `GIONG_DRIVER` ([#173](https://github.com/giong-run/Giong/pull/173)).
- **giong**: `ResolverConfig::parse` (and so `ResolverConfig::system`) keeps a
  `nameserver` with a zone, such as `fe80::1%en0`, as a scoped IPv6 address; it was skipped,
  which could leave only the `127.0.0.1` fallback
  ([#173](https://github.com/giong-run/Giong/pull/173)).

## [1.1.0] - 2026-11-21

gRPC on giong: three new crates, giong-proto, giong-grpc-build and giong-grpc. Also HTTP
trailers and streamed request bodies, a client that connects ahead of requests and pings
idle HTTP/2 connections, batched PostgreSQL reads (off by default), faster large uploads,
and a fix for an idle epoll worker spinning after a file operation. Nothing is removed or
changed in meaning; upgrading from 1.0 needs no code changes.

### Added

- **giong-http: trailer fields.** `Trailers` holds the fields sent after a body. A streamed
  response ends with them through `BodySender::send_trailers` (a last HEADERS frame over
  HTTP/2, after the last chunk over HTTP/1.1), a handler reads a streamed request's with
  `BodyStream::trailers`, and the client reads a response's with
  `StreamingResponse::trailers`. Fields that mean nothing after a body (`content-length`,
  `host`, `set-cookie` and the like) are refused when trailers are built (`GIONG-E1122`,
  `HttpInvalidTrailer`) and dropped when they are received. Until now trailers were
  checked and dropped, which a request body received whole still does; a streamed one's
  trailers count against `max_head_size` over HTTP/2.
- **giong-http client: request bodies written piece by piece.**
  `RequestBuilder::streamed_body` returns a `RequestBody` to send the pieces through, with
  backpressure, `abort` and `send_trailers`. Over HTTP/2 the response is read while the
  request is still being written, so requests and responses can alternate on one stream;
  over HTTP/1.1 the body is sent chunked and the response read after it. Redirects are not
  followed for such a request, and it is sent again after a refusal only if no piece had
  been taken.

- **giong-http: `BodySender::closed`** waits until the client of a streamed response is
  gone (it reset the stream or its connection closed), for a handler that produces a
  response on its own and should stop when nobody reads it.
- **giong-grpc** (new crate): gRPC servers and clients on giong-http's HTTP/2. The four
  kinds of call (unary, server streaming, client streaming, bidirectional), deadlines sent
  and enforced on both sides, cancellation that drops the server's handler, text and
  binary metadata, statuses with details, gzip per message, message size limits (4 MiB by
  default), TLS through ALPN. A streaming response's headers go out with its first message, or as
  a Trailers-Only response when the handler ends without sending one, as grpc-go and tonic
  do: metadata set before the first message still arrives first. `giong_grpc::Server` is a giong-http handler; a `Channel`
  shares HTTP/2 connections between calls. The statuses it raises itself carry
  `GIONG-E4101` to `GIONG-E4110` with the cause and the fix. Tested against grpc-go in
  both directions with the cases of gRPC's interoperability specification, on io_uring and
  epoll (`giong-grpc/interop/run.sh`, the `gRPC` workflow), and by hand against tonic
  0.14.2's interop client and server (the eleven cases they implement). Measured against tonic 0.14
  with `bench/grpc.sh` (4-core cloud VM, median of 10 rounds): a one-thread server does 30%
  to 50% more 100-byte unary calls a second, 21% to 25% more 10,000-byte ones, 48% to 50%
  more round trips on bidirectional streams and 3.8 to 4.0 times the messages of a server
  stream, and holds 5.7 kB instead of 11.6 kB per open stream. A one-thread client is level
  to 14% ahead (round trips against tonic's server, which that row measures: −1.7%). Tables and
  what was not measured: `giong-grpc/README.md`; raw data: `bench/results/grpc/`.
- **giong-grpc: health checking and server reflection.** `giong_grpc::health::Health`
  serves `grpc.health.v1.Health` (Check, List, Watch) from statuses the program sets from
  any thread, with `check` and `watch` for clients; `giong_grpc::reflection::Reflection`
  serves `grpc.reflection.v1` and `v1alpha`, so `grpcurl` lists, describes and calls a
  server's methods without its `.proto` files.
- **giong-proto** (new crate): Protocol Buffers decoded as views over the receive buffer,
  with no copy and no allocation for strings, bytes, repeated fields and maps, and message
  structs whose fields borrow for encoding. Passes Google's protobuf conformance suite and
  is fuzzed against prost. Codes `GIONG-E4001` to `GIONG-E4008`.
- **giong-grpc-build** (new crate): generates the giong-proto messages and, for each
  service, a trait to implement, a server that routes calls to it and a client, from
  `.proto` files at build time. The files are parsed in Rust (protox): no `protoc` to
  install. The generated file also carries the descriptors reflection serves.
- **giong-http**: `Client::preconnect(url)` opens a connection to an origin before the first
  request needs it (DNS, TCP, the proxy tunnel and the TLS handshake, with the client's
  settings) and returns the version it speaks, without sending a request. Requests made
  while it is being opened wait for it and share it once ALPN picks HTTP/2; when ALPN picks
  HTTP/1.1 the connection goes among the idle ones and the waiting requests open their own;
  when it fails or the call is dropped, the first request waiting opens one. No request is
  sent twice. Bounded by the client's timeout; cancel safe. Asked for in
  [#154](https://github.com/giong-run/Giong/issues/154) by a service that warms its client up
  while requests arrive ([#184](https://github.com/giong-run/Giong/pull/184)).
- **giong-http**: `Client::ping_idle_http2(url, deadline)` sends a PING on each idle HTTP/2
  connection to an origin and waits up to `deadline` for the acknowledgements; it returns
  how many answered. A connection that answers counts as used (its idle timeout starts
  again). One that does not answer in time and still carries no request is closed at once
  and takes no more requests (`GIONG-E1103`); one that carried a request during the probe
  is left open. A probe in flight keeps the idle timeout from closing the connection, and
  a GOAWAY read with the acknowledgement fails the call (`GIONG-E1106`). Only
  acknowledgements of the client's own PINGs count. The client never pings unless asked.
  ([#184](https://github.com/giong-run/Giong/pull/184))
- **giong-postgres: batched reads** (`Config::batch_reads`, off by default). A pool sends
  the `SELECT`s waiting for one shared connection under one `Sync`, at most 16, never
  waiting for more, behind a prepared statement that makes their transaction read-only.
  The server replies and wakes the client once per batch instead of once per statement: with
  the database as the limit, 3.4 times the one-row lookups (198.3k against 58.7k a second
  on one server core, p99 0.56 ms against 2.0 ms), 18% more on three cores, nothing for
  100-row reads, and little on the full path of an HTTP request (`bench/db-path.sh`, new),
  where the HTTP side is the limit. A `SELECT` that writes fails in the batch with `25006`
  and is sent again alone; statements the server skipped after an error in their batch are
  sent again one by one, as are the other statements of a batch that a failure or a failed
  commit rolled back. A `SELECT` that calls `set_config` runs alone, so that a
  transaction-local setting does not reach other tasks' statements; not for functions that
  make such settings (row-level security set up per request), which a statement's text does
  not show. A batch holds the locks its statements took until it ends, so a statement of a
  batch gives up a lock wait within 50 ms, and one that fails in a batch with a lock
  timeout, a deadlock or a serialization failure is sent again alone: a batch cannot
  deadlock with a transaction that its statements one by one would not (a migration
  locking two tables). MySQL's protocol has no equivalent.
- `bench/db-path.sh`: an HTTP request that reads one row from PostgreSQL or MySQL, answered
  as JSON, on giong against axum with deadpool-postgres and with SQLx, for throughput,
  p50/p99 under load and the latency of one request at a time.

### Changed

- **giong-http client: HTTP/2 requests sent with `send_streaming` carry `te: trailers`**,
  since their trailers can now be read; servers that only send them to a client that asks
  (gRPC) do so. Requests sent with `send` are as before.
- **giong-http client** (performance): a request costs 1.0% to 1.4% more instructions than
  in 1.0.0-rc.1 (`bench/instr`: `http1-client` 30,512 to 30,939, `h2` 43,059 to 43,563,
  `https` 42,596 to 43,175 on io_uring), the price of request bodies that can be streamed;
  allocations and the memory of idle connections are unchanged. The baseline is updated.
- **giong-http** (performance): the HTTP/2 server puts the small pieces a handler sends one
  after the other through `BodySender::send` into one DATA frame (up to 16 KiB) when they
  are ready in the same turn of the connection, and lets handlers that were woken while it
  polled them go on for up to 32 rounds before it writes, instead of a frame and a write
  for each piece. `send` waits for the connection to take each piece as before.
- **giong-http** (performance): the HTTP/2 server sends the answers to a burst of short
  requests in one write: answers whose bytes fit in one DATA frame fill the output up to
  768 KiB, where it stopped at 64 KiB, and with one write in flight a connection waited a
  turn of the worker for each further write. Streamed and file bodies still stop at 64 KiB.
  The bytes in the output now count against the connection's budget for unsent responses
  until they are written, so a connection holds no more than before. 10,000-byte gRPC unary
  calls from tonic's client on one server thread (`bench/grpc.sh`, 4-core cloud VM,
  io_uring): 62,597 to 89,862 calls a second with 16 in flight per connection.
- **giong-http client** (performance): over HTTP/2, `StreamingResponse::chunk` hands over a
  received DATA frame's buffer as it is (small frames still arrive joined) instead of
  copying the frames that wait into one piece. Pieces stay within 64 KiB as documented.
- **giong-http**: a request body of 64 KiB or more is received straight into the request
  buffer, instead of being copied there out of the runtime's receive buffers. Uploads of
  1 MiB are 2.2 to 2.3 times as fast and use 53 to 58% less CPU, on both drivers (3 MiB:
  2.4 to 5.2 times), and small requests on the same connections are 1.2 to 1.4 times as
  fast; memory per idle connection and small requests alone are unchanged
  ([#194](https://github.com/giong-run/Giong/pull/194), `bench/results/upload-recv-into/`).

- **giong-http** (memory): an idle server connection holds 8 bytes more over HTTP/1.1
  (`bench/instr` idle heap: 1,979.9 to 1,988.2 bytes on io_uring, 2,158.1 to 2,166.1 on
  epoll) and 24 bytes more over HTTP/2 (4,473.4 to 4,497.4 and 4,555.6 to 4,579.6), against
  the 1.0 baseline; within the 1% that `bench/instr` allows. Which 1.1 change adds it is not
  isolated yet.

### Fixed

- **giong**: an idle worker on the epoll driver no longer spins at full CPU after a file
  operation. A blocking job that finished while its worker took the results rang the
  worker's bell after the results were gone; the bell stayed readable with nothing to
  take, and every later wait ended at once until the next file operation finished. The
  wait that sees such a ring now resets it.
- **giong-http**: on an HTTP/2 connection with more streamed request bodies open at once
  than the body budget has full windows for (from the fourth, with the default budget of
  1 MiB), the streams after the first few were never given flow-control window again once they had
  used the window they started with, although their handlers had read everything: they
  stalled until an older stream ended, and for good next to streams that never end
  (bidirectional gRPC streams, long uploads read as they arrive). A stream whose handler
  has taken what it sent now gets back the window it started with, which the budget keeps
  for it while it is open; windows beyond that are still granted only within the budget.
  A body received whole before its handler runs holds what it received, so it gets no
  window past the budget. Found with 16 bidirectional gRPC streams on one connection, of
  which three made progress.
- **giong-http**: a timeout of `Duration::MAX` (or anything past what the clock can add)
  given to `Server::idle_timeout`, `request_timeout`, `write_timeout`, `shutdown_linger`,
  `ClientBuilder::timeout`, `connect_timeout`, `idle_timeout` or `RequestBuilder::timeout`
  panicked when it was added to the clock, in the connection's task. Such a timeout now
  counts as a century: no timeout.

## [1.0.1] - 2026-11-21

One fix: on Linux 6.18, a worker with `spin_before_park` could spin at 100% CPU for good.
Nothing else changes; upgrading from 1.0.0 needs no code changes.

### Fixed

- A worker with `spin_before_park` could stop blocking for good and burn its core: the
  io_uring driver counted the kernel's deferred-work flag (`IORING_SQ_TASKRUN`) as
  completions waiting, and Linux 6.18 (`DEFER_TASKRUN`) can leave that flag set after the
  work has run. The spin loop then found "work" on every look, entered the kernel, found
  nothing and looked again, at 100% CPU and without ever reaching its other checks. Seen
  in about one of 70 runs of a benchmark streaming 10 million messages between two
  processes. The driver now runs the deferred work and lets the completion queue decide.

## [1.0.0] - 2026-11-21

The first stable release. The code is that of 1.0.0-rc.1, unchanged: the API is frozen
([STABILITY.md](docs/STABILITY.md)), and from here on a 1.x release adds and never changes
what an existing name means. Coming from 0.8.0, the entries of 1.0.0-rc.1 below say what
was removed or renamed and how to migrate.

### Added

- A soak test for `giong-tls` (`giong-tls/tests/soak.rs`, `scripts/check.sh soak tls`): TLS
  1.3 and 1.2 between giong's own acceptor and connector on every worker, resumed sessions
  and full handshakes, kernel TLS on half the stream ends where the `tls` module is loaded,
  clean closes, dropped connections, handshakes given up, receives cancelled and taken up
  again, writes cancelled inside a record; afterwards no descriptor, memory or driver state
  may be left over. CI runs it every night beside the runtime's soak, and for a minute on
  the 6.12 and 6.18 kernel jobs of every change
  ([#171](https://github.com/giong-run/Giong/pull/171)). Both soak tests count the connects
  Linux refuses on its own when a port is reused right after an aborted connection, apart
  from real errors, and fail when more than one in 50 million is refused
  ([#176](https://github.com/giong-run/Giong/pull/176)).

### Changed

- No change to the code of the published crates since 1.0.0-rc.1 beyond their version
  number and one lint attribute (`#![warn(missing_docs)]` in `giong`). What was checked on
  the release candidate before this release: four hours of soak per driver on bare metal
  (about 320 million connections each, no leak, crash or stall;
  [#169](https://github.com/giong-run/Giong/pull/169)), the TLS soak above, the test suite
  under AddressSanitizer, and use in a service whose author reported no error.

## [1.0.0-rc.1] - 2026-11-20

### Security

- **giong-http**: the server refuses new connections while the process is close to running
  out of memory, instead of taking on connections until the kernel's out-of-memory killer
  ends it with every connection it holds. Before each accept it checks what is left (the
  smaller of what the process's cgroup allows, page cache aside, and the machine's
  `MemAvailable`), and below a reserve it answers new connections without TLS with `503`,
  `Retry-After: 1` and `GIONG-E1121`, and closes new TLS connections before their
  handshake; the connections it holds keep being served. The reserve is
  `Server::min_free_memory` (new), by default a tenth of the memory limit, between 16 and
  256 MiB; `0` turns the check off. Found on bare metal in a container of 1 CPU and 512
  MiB, where 0.8.0 was killed at 36,400 idle HTTPS connections (with `max_connections`
  raised); the default limit of 10,000 connections per worker was enough to get it killed
  in smaller containers too: 7,900 idle HTTPS connections in 96 MiB, or 9,100 plain ones in
  32 MiB (cgroup v1, which leaves kernel socket memory out). With the check, the same runs
  refuse at 6,500 and 6,600 connections and stay up. CI runs it in a container of 48 MiB
  with one and four workers on both drivers (`scripts/idle-connections.sh`).

### Added

- **All crates**: every public async fn says in its documentation whether it is cancel
  safe and, when it is not, what a dropped future leaves behind (a statement that may
  still run, a datagram that may be sent, a file that may be created).
  `tests/cancel_docs.rs` fails a public async fn without it.
- **Docs**: `docs/STABILITY.md` says what a cancelled operation does on both drivers (it
  may still happen; buffers and descriptors stay with the driver until the kernel is done
  with them; a close is never cancelled; a transaction never commits a statement whose
  outcome it does not know) and which limits wait and which refuse by default, which 1.x
  will not change. `docs/RELEASING.md` gives the checklist a 1.0 release candidate carries:
  the soaked commit, the release commit, what changed between them, the tests run again
  and the soak that change got, sized by what changed (none, 2 to 4 hours, or 72).
- **giong-tls**: `TlsConnector::with_root_pem_any_name(pem)` trusts the given authorities
  without checking the host name (`ssl-mode=VERIFY_CA` in giong-mysql, which now uses it
  instead of a rustls verifier of its own). `CertificateDer` (from `rustls-pki-types` 1.x,
  what `TlsStream::peer_certificates` returns) is re-exported.
- **giong-tls**: the server side without rustls' types. `Certificates` holds one or
  several certificate chains: `TlsAcceptor::with_certificates` presents the one valid for
  the name the client asks for (SNI), and `Certificates::replace_pem` swaps the set while
  the server runs, for renewed certificates. `TlsAcceptor::require_client_cert` and
  `request_client_cert` turn on mutual TLS. The `post-quantum` feature uses aws-lc-rs and
  offers the X25519MLKEM768 key exchange first. New error code `GIONG-E2013`
  (`Code::TlsConfig`) in giong.

- **giong-http**: `Server::min_free_memory`, and the error code `GIONG-E1121`
  (`Code::HttpServerLowMemory`) in giong.
- **giong-mysql**, **giong-redis** (**behaviour change**): `Pool::idle_timeout`,
  `Pool::max_lifetime` and `PoolStats::recycled`, with giong-postgres's defaults and
  meaning, so the three pools are configured the same way before the 1.0 API freeze. A
  pooled connection unused for 10 minutes is now closed, and one older than 30 minutes (less
  up to a tenth at random) takes no new statement or command and is closed once the ones on
  it are answered, or when it comes back from `get()` or `take()`; the pool opens another
  when needed. Before, a connection stayed open until the server or the network closed it,
  so a pool kept talking to the old primary after a DNS failover. giong-redis reads no
  clock on the path of a shared command for this: a command marks its connection used, and
  the pool's sweep, which runs every quarter of the shorter of the two settings (at most
  every 30 seconds), turns the mark into a time. `observe` snapshots and giong-mcp report
  `recycled` for the two pools.
- **giong-postgres**, **giong-mysql**: `Error::server_code()`, the name giong-redis already
  used for the code the server sent (`code()` named a different thing in each crate), and
  `Error::is_transient()`, as giong-redis and giong-http's client have: true for a failed
  connect, a closed connection, a pool timeout, and the server errors a retry can cure
  (giong-postgres: class `08`, `40001`, `40P01`, `55P03`, `53300`, `57P01`-`57P03`, `25006`;
  giong-mysql: 1213, 1205, 1040, 1203, 1053, 1792, 1836, 1927, and 1290 for a read-only
  server).
- **giong**: `sync::mpsc::unbounded()`, the new name of `sync::mpsc::channel()`. Tokio's
  `mpsc::channel(n)` is bounded, so code ported from Tokio, or written from memory of it,
  took giong's `channel()` for a bounded channel; `bounded(n)` is that one here. Its halves
  are now `UnboundedSender` and `UnboundedReceiver`, as in Tokio, and the short names
  `Sender` and `Receiver` go to the bounded channel, whose memory has a limit (see
  *Removed*).
- **giong-postgres**: `Config::database`, the name giong-mysql and giong-redis use. The URL
  parameter is still `dbname`, as libpq spells it.

### Changed

- **Breaking:** **giong-mcp**: `FromEnv` is `#[non_exhaustive]`, like every other enum that
  is not complete by nature, so a `match` on it needs a `_` arm. `FromEnv::server()` and
  `FromEnv::error()` are unchanged.
- **giong-tls** (breaking): rustls' types are out of the stable API, so that a new rustls
  version, which giong-tls will take up during 1.x, breaks nothing. The rustls
  configurations that `TlsAcceptor::new` and `TlsConnector::new` took go to the new
  `TlsAcceptor::from_rustls` and `TlsConnector::from_rustls`, which need the new
  `unstable-rustls` feature, as do `KtlsSupport::supports` and the `rustls` re-export (no
  longer there without it). That feature is outside the semver promise: it follows the
  rustls version giong-tls uses.

- **giong-tls** (**behaviour change**): `TlsAcceptor::from_pem` picks AES-128-GCM first of
  the cipher suites both sides allow, whatever order the client lists, as Go's and
  BoringSSL's servers do; a client that lists ChaCha20-Poly1305 before every AES-GCM suite
  (one without AES instructions) still gets ChaCha20. OpenSSL's clients (wrk, curl, Python)
  list AES-256-GCM first, whose TLS 1.3 suite hashes with SHA-384, about a sixth of a
  resumed handshake's CPU time. With `bench/tls.sh` (4-vCPU VM, 7 rounds, raw data in
  `bench/results/tls/`), new connections went from 6.8k to 8.4k per second (142 to 116 µs
  of CPU each) together with the next entry, against 7.1k for axum + rustls; axum set to
  the same order reaches the same 8.4k, so the suite is most of the gain. 64 KiB responses
  went from 26.3k to 31.9k per second. An acceptor made with `TlsAcceptor::new` uses its
  configuration as given.
- **giong-tls**: fewer TCP segments per connection. A TLS 1.3 server's session tickets
  wait for its first response, or for a receive that has to wait, instead of going out
  alone; later key updates answering the peer's wait the same way; `shutdown` sends
  `close_notify` with `MSG_MORE`, so it shares the FIN's segment; and the pieces of one
  vectored write share one send. Per `Connection: close` request, both directions: 14.4
  segments against 16.5 (axum + rustls: 14.0), and p99 latency 4.2 ms against 5.8.
- **giong-compat**: a write at least as large as the write buffer's limit (64 KiB by
  default), with nothing buffered or being sent before it, goes straight from the caller's
  memory to the socket in one `sendmsg(2)` that does not wait, as `BufWriter` and Tokio's
  streams do, instead of being copied into the buffer first; what the socket cannot take
  at once is still buffered. `bench/compat.sh` (raw data in `bench/results/compat/`): CPU
  per KiB sent 378 ns against 400 for 0.8.0's `Compat`, and within 2–9% of Tokio over two
  sessions (0.8.0's measured 25% above it the same morning). Receiving is unchanged by it: 30% more CPU per byte than Tokio
  with `read`, 17% with `AsyncBufRead`, most of it in giong's own receive; 19% and 14% with
  the 16 KiB receive buffers below, where `Compat` sends at 6% less CPU per KiB than Tokio.
- **giong-tls** (**behaviour change**): `TlsStream::shutdown` returns `Ok` when the
  `close_notify` cannot be sent because the peer has closed its socket already (`EPIPE`,
  `ECONNRESET`): the sending direction is closed either way and nobody is left to tell.
  An h2 server over `Compat` reported such a client's clean departure as an error.
- **giong-postgres**, **giong-mysql**, **giong-redis**: on plain TCP and Unix sockets a
  connection has the kernel write what the server sends straight into its read buffer (a
  one-off receive of up to 64 KiB) instead of copying it there from the runtime's pooled
  buffers, so each byte is copied once on the way in instead of twice. Measured with
  `bench/redis.sh`, `bench/postgres.sh` and `bench/mysql.sh` (medians of 5 rounds,
  `bench/results/`): giong-redis `GET` of 8 KiB values with four connections went from
  level with redis-rs (259k against 269k per second) to 345k against 276k, and with one
  connection from about 240k to 375k (redis-rs 151k); giong-postgres's pool of 4 from 243.9k to
  303.8k point lookups and 53.9k to 72.9k 100-row reads; giong-mysql's from 138.1k to 152.1k
  and 34.3k to 38.3k; with pools of 3 (the size the READMEs advise for a 3-core server), 240.7k to
  311.4k and 138.7k to 150.7k point lookups. Small Redis commands are unchanged. Each connection's read buffer now
  keeps 64 KiB of room (it was 8 or 16 KiB, with the received bytes in the runtime's shared
  pool). TLS connections read as before. giong-postgres with one connection shared by every
  task stays 7–9% behind tokio-postgres (47.7k against 51.4k point lookups): the server is
  the limit there and spends half its time sending one reply per statement; the
  giong-postgres README says why it does not merge statements under one `Sync`.
- **giong-http**: the client's `RequestBuilder::header` takes `impl AsRef<str>` for the value,
  as the server's `Response::header` does, so `.header("X-Id", id.to_string())` needs no `&`.
  A call that passed a `&str` or `&String` compiles as before; one that relied on the
  parameter being `&str` to infer a type (`value.as_ref()`, `.into()`) now needs `&str` written
  out. `cargo-semver-checks` reports no break.
- **Docs**: giong-web's `Router::layer` and README say that the first middleware added is
  the outermost, the reverse of axum's `Router::layer`, so code ported from axum lists its
  layers the other way round.
- **Docs**: CONTRIBUTING.md lists every fuzz target (`response_body`, the PostgreSQL and
  MySQL `session` targets and the resolver's two were missing); giong-http's
  `Response::json` says it sends bytes that are already JSON; the API freeze record
  (`docs/reviews/2026-11-api-freeze.md`) gains the items of the reviews it had left out.

- **net**: UDP is faster than Tokio's on io_uring and level with it on epoll, on a cloud VM. A UDP echo
  server on one core (64-byte datagrams, veth, `bench/udp-echo.sh`, 5 rounds,
  `bench/results/udp-echo/`) answers 328,000 datagrams a second with 16 tasks on one socket
  on io_uring (259,000 before, Tokio 278,000) and 300,000 with one task (286,000 before,
  Tokio 259,000); on epoll 284,000 in both cases (239,000 and 258,000 before). `UdpSocket::send_to` and `send` send within the call when the
  socket has room, instead of through an operation that waited a turn of the event loop
  (io_uring) or allocated a message header (both), and use `sendto(2)` rather than
  `sendmsg(2)`. The epoll driver receives up to 16 datagrams with one `recvmmsg(2)`. An echo
  now costs one system call on either driver where Tokio makes two. Immediate sends count
  against the task's budget, so a task that only sends still gives way to the others.
  On bare metal (AMD EPYC 4345P, Linux 7.0, the same benchmark;
  `bench/results/bare-metal-epyc-4345p/linux-7.0/post-soak/udp-udp-faster-*`) the server
  core is saturated near a million echoes a second and the runtimes are close: this change
  is behind Tokio with io_uring and 16 tasks (856,000 against 870,000) and with epoll and one
  task (874,000 against 882,000), level with epoll and 16 tasks (879,000), and ahead with
  io_uring and one task (926,000 against 882,000).
- **net**: the epoll driver's UDP path is close to the kernel's ceiling. The same echo
  server answers 336,000 datagrams a second with 16 tasks on epoll (284,000 before, Tokio
  271,000, the kernel-only `recvmmsg`/`sendmmsg` server 390,000) at 4.08 µs of server CPU per
  echo (5.07 before, Tokio 5.33, kernel 3.55), and 351,000 with one task (284,000 before,
  Tokio 307,000) (`bench/results/udp-echo/vm/epoll-deep/`), on a cloud VM. Two changes: datagrams that tasks send while
  other tasks of the worker are runnable go to the kernel at the end of that turn of the
  event loop, in one `sendmmsg(2)` per socket, each sender still getting its own result and
  datagrams of one socket keeping their order (both drivers; a lone sender sends at once);
  and on epoll a datagram socket that has received 64 datagrams leaves the epoll set until a
  task has to wait for it again, because in the set every datagram received and every one
  sent and freed wakes epoll's callback on the socket's wait queue.
  On bare metal (`post-soak/udp-udp-epoll-*`, as above) the margins are small: with 16 tasks
  921,000 on epoll and 902,000 on io_uring against Tokio's 870,000, ahead in every round;
  with one task 893,000 and 876,000 against 863,000, a tie within the noise between rounds.

- **runtime**, **sync**, **time**, **fs**, **net**: the core of the runtime is faster than
  Tokio's in every workload of the new `bench/core.sh`, which runs the same code on giong,
  Tokio (current-thread, `LocalSet` and multi-thread), monoio, glommio, compio and smol.
  Medians of 5 rounds on the 4 vCPU cloud VM, ns per operation, io_uring
  (`bench/results/core/vm/`): spawning and joining a task 92 (184 before; Tokio 174 to 226),
  a thread outside the runtime feeding a task over `mpsc` 64 (194; Tokio 155 to 167), one
  task feeding another 31 (40; Tokio 58 to 62), a chain of 1,000 tasks passing a token 220
  (270; Tokio 289), a task sleeping once among 100,000 688 (748; Tokio 886 to 935), a
  loopback TCP round trip with both ends on one thread 4,650 (4,930; Tokio 5,230). On
  epoll, two tasks bouncing a value over channels take 222 instead of 531 (Tokio 481); the
  TCP round trip there is level with Tokio's (5,304 against 5,231, the same system calls).
  monoio and glommio stay ahead on spawning and on their channels, which only work within
  one thread; giong's channels also carry values between threads. Files (`bench/fs.sh`,
  page cache, one core, `bench/results/fs/`): 4 KiB at a random offset 1,328,000 reads a
  second with one task (981,000 before; blocking `std` 1,313,000, monoio 968,000, compio
  892,000, Tokio 163,000), whole 4 KiB files 437,000 a second (185,000; monoio 375,000,
  Tokio 135,000) and 517,000 with 64 tasks (317,000; monoio 338,000). The changes:
  - a task and its join state are one allocation, the waker a poll lends the task holds no
    reference count of its own, and a finished task's waker state serves the next spawn when
    no waker of it is left;
  - the unbounded `mpsc` receiver takes everything queued under one lock when its own values
    run out, instead of locking once per value;
  - sleeps polled in the same turn of the event loop share one clock reading; a deadline
    within a millisecond of it reads the clock again, so a zero timeout still ends at once;
  - `File::read_at` (and so `fs::read`) first tries `preadv2` with `RWF_NOWAIT`, which copies
    from the page cache without waiting for the disk, and goes to the driver only when that
    returns nothing; `fs::read` takes its size hint from `fstat`;
  - on io_uring, a TCP or Unix stream send by the only runnable task goes out with
    `send(MSG_DONTWAIT)` instead of waiting a turn of the loop for its completion (with other
    tasks runnable, sends still reach the kernel together through the ring, and no send can
    overtake one still in the ring);
  - on epoll, a busy worker looks for I/O every 61 polls, as Tokio does, instead of making
    an `epoll_wait` call at every turn of the loop.

- **runtime**: the default receive buffers are 16 KiB instead of 8 KiB
  (`Builder::recv_buffers(512, 16 * 1024)`). Each receive brings at most one buffer, so a
  bulk receive takes half the receives: giong's own `recv` of a 2 GiB stream spends 124 ns
  of CPU per KiB instead of 142 (Tokio 120; medians of 7 interleaved rounds, `bench/compat`).
  The memory a worker reserves for its pool doubles, to 8 MiB of address space, of which it
  touches only the buffers it lends (16 at first): measured with `bench/memory.sh` (10,000
  connections, 4 workers), memory per open, idle and pending connection and the peak under
  load did not change. On kernels without packed buffers (before 6.12), where every stream
  receive takes a whole buffer, a buffer the application holds now pins 16 KiB instead of
  8. A datagram received with `recv_from` can now carry up to 16 KiB − 44 bytes before it
  is cut off.

### Removed

The names the API review replaced go outright, without deprecated aliases: nothing runs
giong in production yet, and after 1.0.0 a name can only be deprecated, never removed.

- **Breaking:** **giong**: `sync::mpsc::channel()`; use `sync::mpsc::unbounded()`.
  `sync::mpsc::Sender` and `Receiver` no longer name the unbounded channel's halves, which
  are `UnboundedSender` and `UnboundedReceiver`: they are now the halves of the bounded
  channel, as in Tokio, and `BoundedSender` and `BoundedReceiver` are removed. To migrate
  from 0.8, rename in this order: `channel()` to `unbounded()`, `Sender` and `Receiver` to
  `UnboundedSender` and `UnboundedReceiver`, then `BoundedSender` and `BoundedReceiver` to
  `Sender` and `Receiver`. Code that skips a step does not compile: the two kinds of
  halves have different methods (`send` waits on the bounded one).
- **Breaking:** **giong-postgres**, **giong-mysql**: `Error::code()`; use
  `Error::server_code()`, which returns the same value.
- **Breaking:** **giong-postgres**: `Config::dbname`; use `Config::database`. The URL
  parameter is still `dbname`.
- **Breaking:** **giong-tls**: `TlsAcceptor::new`, `TlsConnector::new` and
  `TlsConnector::with_roots`, which took rustls' types. Use
  `TlsAcceptor::with_certificates`, and `TlsConnector::with_system_roots`, `with_root_pem`
  or `with_root_pem_any_name`; for a rustls configuration of your own, `from_rustls` with
  the `unstable-rustls` feature, which is outside the semver promise.

Three shortcuts that did what another function already does go as well, so that each task
has one spelling:

- **Breaking:** **giong-tls**: `TlsAcceptor::from_pem(cert, key)`; write
  `TlsAcceptor::with_certificates(&Certificates::from_pem(cert, key)?)`. The acceptor is
  the same (same cipher suite order, no ALPN), and the `Certificates` set is what a
  service needs anyway to replace a renewed certificate while it runs.
- **Breaking:** **giong-redis**: `Cmd::new(name)`; use `cmd(name)`.
- **Breaking:** **giong**: `observe::register_rc(&rc)`; use `observe::register` with
  `Rc::downgrade(&rc)` as a `Weak<dyn Source>`.

### Fixed

- **giong-postgres**: a `Transaction` in which a statement was given up before its answer
  came (its future dropped, by a timeout say) could still commit, although the statement
  may have run on the server unseen. As in giong-mysql, the transaction now refuses every
  later statement and `commit` with an `ErrorKind::Db` error that says so, sends nothing
  more, and is rolled back when dropped. In both crates a statement whose answer had
  arrived before its future was dropped no longer counts, since its outcome is known
  (giong-mysql refused the commit for it too).
- A `File::close` whose future was dropped after it was first polled could leave the
  descriptor open with nobody owning it: on the epoll driver when no blocking thread had
  started the close yet, and on io_uring when the kernel had handed it to a worker thread
  (network filesystems, FUSE). The close is no longer cancelled; it runs to the end and
  only its result is lost.
- **net**: tasks that share a `UdpSocket` and wait in `recv_from` at the same time are each
  woken for a datagram of their own. On io_uring they shared one wake-up slot: only the
  last task to wait was woken, the others saw their datagrams only when something else
  woke them, and a server of 16 tasks on one socket made one kernel entry per datagram. A
  task that stops waiting (its receive timed out) no longer takes the wake-up of the next
  datagram.
- **giong-http**: requests sent at once to an `https` origin the client had no connection to
  yet each opened a connection and did a TLS handshake of their own, up to
  `max_connections_per_host`, because the pool learned that the origin speaks HTTP/2 only
  once the first handshake was over. They now wait for that first connection while ALPN may
  still pick HTTP/2, and share it when it does; when it picks HTTP/1.1 they open their own
  as before, and when the first one fails or is dropped the next in line opens one. 64
  requests to a new loopback origin on one worker: 16 TLS connections and 4.70 ms before, 1
  and 0.78 ms after (median of 21 rounds). Reported from a service that warms its client up
  while requests arrive (#154).
- `UdpSocket::bind` to a port no other socket of the process held could fail with
  `AddrInUse` for a port that nothing held, while any thread of the process read
  `/proc/self/fd` (`lsof`, `ss -p`, monitoring agents, `giong-mcp`'s count of open
  descriptors). The first bind of a port checked it with a probe socket, bound and closed
  again; a socket closed while such a reader holds it keeps its port for a few
  microseconds, and the real bind came right after. The first socket of a port is now
  bound without `SO_REUSEPORT` itself and sets it once bound, so nothing is closed before
  the bind. `TcpListener::bind` takes the same path (it was not affected). Seen as the
  rare `AddrInUse` of the UDP rebind test on CI; reproduced without giong at 8 to 105
  refused binds in about 119,000 with two threads reading `/proc/self/fd`, none without.
- **giong-postgres**: `Pool::max_lifetime(Duration::MAX)` panicked with an overflow when the
  pool opened its first connection (the random part of the lifetime was computed as a tenth
  of it times up to 999); a lifetime too long for the clock now means none, as
  `wait_timeout(Duration::MAX)` does in giong-redis. Found while adding the same setting to
  the other two pools.
- **giong-tls**: a cancelled `TlsStream::recv` could end the stream's sending for good.
  A receive with nothing to read first sends what the connection owes the peer (a TLS 1.3
  server's session tickets after the handshake, the answer to a key update); on io_uring
  that send stayed with the kernel across the poll, and a receive dropped then (a short
  `timeout`, a `select`) left the record stream cut, so every later write failed with
  `GIONG-E2008`. Such records now leave in one `send(2)` that does not wait: what the
  socket takes is sent, the rest goes out first with the next send or receive, in order,
  and no receive holds a send that dropping it could cut. With kernel TLS the answer to a
  key update and alerts go the same way, and a key update the socket has no room for is
  paid by the next send. `recv` is cancel safe without exception; its documentation said
  otherwise. Found as a rare failure of `recv_is_cancel_safe` under ThreadSanitizer.
- **giong-tls**: with kernel TLS, a `KeyUpdate` asking for new keys that reached the socket
  together with the end of the handshake (a peer that renews its keys at once) was never
  answered, and the peer could not decrypt anything sent to it afterwards. The handshake
  read whatever had arrived, rustls took the `KeyUpdate`, changed its sending key and kept
  the answer for a write that never came once the keys went to the kernel. The handshake
  now reads record by record from the moment this side has sent its first flight, so every
  record after the peer's last handshake record stays in the socket for the kernel, which
  answers the key update like any other. A kernel TLS handshake makes a few more small
  reads for it (two per record of the peer's later flights); handshakes in the process
  are unchanged.
- **giong-tls**: the fix for a cancelled `recv` above made every idle TLS connection hold
  the buffer its session tickets had passed through: about 200 bytes more heap per idle
  HTTPS connection (10,981 bytes on io_uring against the 10,784 recorded before it). The
  buffer is now given back as soon as it is empty: 10,798 bytes on io_uring and 10,849 on
  epoll (`instr`, 2,000 idle connections), within 30 bytes of the figures recorded before
  the fix (10,784 and 10,821). What stays of that fix's cost is one field in the stream
  and two checks per write: 0.4% more instructions per HTTPS request (44,780 against
  44,604 on io_uring, 43,255 against 43,090 on epoll).
- **giong-http**: an idle HTTP/2 connection took 61% more resident memory in 0.8.0 than in
  0.5.0 (6.78 KiB against 4.21 on bare metal, `bench/h2.sh`, 5,000 connections that made
  one request each). Since 0.8.0 a connection kept the memory for its streams for a second
  after each request, so that requests following one another allocate none of it: when
  thousands of connections open together, all of them held it at once, and the allocator
  kept the pages after it was freed. A connection now keeps it only once a request has
  followed another within that second. Since 0.6.0 the queue of handlers to start also
  reserved room for four requests (672 bytes) on its first use; it now starts with room for
  one, as the slots for streams now do too (they took room for four, 1,408 bytes). Measured on a
  4-vCPU VM (Linux 6.18, `bench/hold`, 5,000 connections, one worker), resident memory per
  connection, 0.5.0 / 0.8.0 / now (raw data in `bench/results/low-memory/`): idle 4.56 / 7.09 / 4.54 KiB, one request in progress
  6.68 / 7.42 / 5.88 KiB, ten requests in progress 19.09 / 21.65 / 19.09 KiB. The `instr`
  job did not catch it: its `idle-h2` case opened connections without making a request.
  It now makes one on each, as `bench/h2.sh` does.
- **giong-http**: the first version of the fix above, merged in #125, gave the queue of
  handlers to start back each time it emptied after growing past four. A client with many
  streams in flight grows and empties it all the time, so every burst allocated it again: on
  bare metal HTTP/2 served 4.6% fewer requests per second (1.519M against 1.593M, `bench/h2.sh`
  json). The queue is now given back after the first burst only, which keeps ten long
  requests opened at once from holding it, and kept from the second on until the connection
  is idle. Instructions per request against 0.8.0 (callgrind, `h2load` with 10 connections,
  4-vCPU VM; raw data in `bench/results/low-memory/`): one stream at a time +1.2% before,
  +0.4% now; ten streams +2.1% / +0.3%; a hundred +4.5% / +1.1%. Memory stays as above. The
  `instr` job sent one request at a time and missed it; its new `h2-streams` case sends ten
  at once on one connection, with a limit of 0.5%.
- **giong**: `UnixStream::recv` could miss the end of the stream on Linux 6.18 with
  io_uring, and wait until the peer closed the socket. When the last data arrived
  together with the peer's `shutdown(Write)`, the kernel's multishot receive took the
  data and went back to waiting without reporting the end (a bare ring without giong
  does the same on 6.18.44 and 6.18.63, with more than 32 buffers of data waiting; 6.12.117
  and TCP sockets do not). A reader that has taken everything received from a Unix socket
  now asks the socket whether the peer has stopped sending, with one `poll` call, and
  starts the receive again if it has. An echo over a Unix socket whose client writes,
  shuts down and reads to the end stalled about once in 8,000 runs with four of them in
  parallel; with the check, 480,000 runs had none. The epoll driver was not affected.
  Sockets from `UnixListener::accept` also no longer try a zero-copy send first, like the
  other Unix sockets.

## [0.8.0] - 2026-11-16

Verified in CI: the checks on the way to 1.0 that need no machines of their own now run on
every change, and none of them found a bug in released code. `cargo-semver-checks` holds
the public API to 0.7.0's. Callgrind counts the instructions and allocations of 16 hot
paths on both drivers, and the memory per idle HTTP/1.1, HTTP/2 and HTTPS connection, and
fails a change that moves any past its limit. Kani proves the small `unsafe` core for every
input within stated bounds. A deterministic simulation runs the epoll driver under lost,
reordered and reset connections, failing disks and jumping clocks, about 210 simulated days
per CI run. Every fuzz target runs for 10 minutes each night, and none has an open crash.
A slow-upload attack runs against a server in a 128 MiB container on every change, behind
the one fix that changes behaviour for running services: the memory budget for requests
being received (under Security). No public API changed; two log outputs did (`Logger`,
`Trace`). This release has no benchmark run on bare metal (that is 0.9); the numbers below
are instruction and allocation counts from `bench/instr`.

### Added

- **CI**: `cargo-semver-checks` checks the public API of every change against the last
  release (0.7.0), so a breaking change fails CI; a release pull request that bumps the
  version may break, as semver allows.
- **CI**: an `instr` job counts with callgrind the instructions and heap allocations of 16
  operations on both drivers (spawn, yield, channels, timeouts, TCP and UDP echo, file
  reads, the HTTP/1.1 server, HTTP/1.1, HTTP/2 and TLS client to server, a giong-web
  route, Redis, PostgreSQL and MySQL queries against in-process fake servers) and the heap
  and resident memory per idle HTTP/1.1, HTTP/2 and HTTPS connection, and fails when one
  moves past its limit from `bench/instr/baseline.csv` (1% for instructions and
  allocations, 2% for heap, 10% for resident memory). The counts repeat within 0.07% on a
  shared runner; raw rounds in `bench/results/instr/`.
- **Testing**: a deterministic simulation (`sim/`, not published) that runs giong's epoll
  driver on a simulated kernel: virtual sockets, epoll, eventfds, clocks, threads and
  disk faults, all chosen by a seed, so a failing run replays exactly with
  `GIONG_SIM_SEED`. It runs the core crate's own tests, HTTP/1, TLS and HTTP/2, Redis,
  PostgreSQL and file scenarios under lost, split, delayed and reset connections, refused
  and dropped connects, reordered datagrams, spurious wake-ups, failing disks and jumping
  clocks, and long runs of months of simulated uptime that check nothing grows per
  request. It needs no change to the crate itself and covers the epoll driver only, not
  io_uring, the kernel or the NIC. `scripts/check.sh sim` runs it; see `sim/README.md`.
- **CI**: Kani proofs of the `unsafe` core, in a new `kani` job and
  `scripts/check.sh kani` (docs/kani.md): the slab (any state up to 5 slots), the receive
  buffer pool against a model of the kernel's buffer rings (any state of 2 buffers, on
  epoll, the whole ring and the packed ring: no buffer both lent to the kernel and held,
  lent twice or lost), the lifetime of an io_uring single-shot operation across cancel,
  completion and a zero-copy notification (every order of events), and `KernelBox`. No bug
  found; each proof caught a planted one. The driver's single-shot lifecycle functions now
  take the slab and the graveyard as arguments and are generic over the entry and leftover
  types, so the proofs run the driver's own code; no behaviour change, and the instruction
  counts are unchanged.

### Security

- **giong-http** (hardening, **behaviour change**): the requests a worker is receiving in
  full now share a memory budget, `Server::max_buffered_request_bytes`. Before, each
  connection was bounded (`max_head_size`, `max_body_size`) and so was the number of
  connections, but not the sum: with the defaults about 11 GiB per worker, and 130 clients
  each sending a 1 MB body one byte short got a one-worker server in a 128 MiB container
  OOM-killed (axum with a `Bytes` route dies at the same point). The budget is 64 MiB per
  worker by default, or a quarter of the process's cgroup memory limit divided among the
  workers if that is less (32 MiB for one worker in 128 MiB), and never less than one
  request at `max_head_size` plus `max_body_size`. Bytes count as they arrive, not as
  announced, from HTTP/1.1 heads and bodies (the first 4 KiB of each request excepted, so
  ordinary requests keep being served) and HTTP/2 bodies, until the request is dropped. A
  request that does not fit is refused without calling its handler: over HTTP/1.1 with `503
  Service Unavailable`, `Retry-After: 1` and `Connection: close`, before its body is read
  when its `Content-Length` already does not fit; over HTTP/2 with `REFUSED_STREAM`, which
  clients retry and which does not count against the client's reset budget. A request larger
  than the whole budget gets `413`. New code `GIONG-E1120` (`Code::HttpServerBusy`), named
  in the `503`'s body and in a line on stderr at most once a minute per worker. What changes
  for a running service: under many large uploads at once, requests past the budget get
  `503` instead of being buffered; streamed bodies (`Handler::stream_body`) are not counted.
  With the fix, 450 such uploads (300 over HTTP/1.1, 150 over HTTP/2) leave a one-worker
  server in a 128 MiB container at a 35 MiB peak. CI runs the attack in a 128 MiB container
  on every change (`slow-uploads` job, `scripts/slow-uploads.sh`). The `max_connections`
  documentation no longer says that the connection limit alone keeps memory bounded;
  `docs/DEPLOYMENT.md` has a section on sizing a container.

### Changed

- **giong-http** (performance): HTTP/2 requests allocate less, and idle HTTPS connections hold
  less memory. An HTTP/2 request made 20 heap allocations in the server besides its
  handler's, now 2 (the request's head and its shared handle). An HTTP/2 connection used to
  give back the memory for its streams (their slots, wakers and queues) each time its last
  stream closed, and allocate it again for the next request. It now keeps it until the
  connection has been idle for a second. The header fields of each request are decoded into
  a buffer the connection reuses, and `content-length` is written without an allocation.
  Measured with `bench/instr` (a giong-http client and server, `GET /json` over HTTP/2):
  66 allocations per request for both ends, now 48, and about 10% fewer instructions. Over
  TLS, the handshake now runs on the heap for its length only, and the connection's task
  no longer holds the TLS stream twice: an idle HTTPS connection holds 10,784 bytes
  instead of 12,400 (rustls, in the process, `idle-https` case). Method, raw rounds and
  where each allocation went: `bench/results/h2-allocs/`.
- **Docs**: a pass over all documentation against the 0.7.0 API. The Rust samples in the
  READMEs, `docs/DEPLOYMENT.md` and `docs/errors/README.md` are now compiled by
  `cargo test -p rest-api --doc`, and run where they need no server; 11 of the 34 did not
  compile before (fragments without their imports or an `async fn`), and three plain-text
  blocks were taken for Rust. Text that still described 0.6: giong-http's README and crate docs called the
  connection cap optional (it is 10,000 per `serve` call), the README's limitations said
  `bind` resolves names with a blocking call (it takes IP addresses only), and
  giong-mysql's `ErrorKind::RowCount`, `Code::MysqlRowCount` and the E3106 page said
  `insert` raises it (it returns `None`). `docs/DEPLOYMENT.md` says how to restart a
  service on the same port now that `bind` refuses a port another process holds.
  `llms.txt` states the address and connection-limit rules. The 0.7.0 migration notes
  below say what implements `net::ToSocketAddrs`, what replaces `version_minor()`, how to
  raise `max_connections`, and that a `match` on giong-redis's `Value` needs a `_` arm.
- **Docs**: a "Choosing crates" section in the README says which crate to reach for: the
  giong crate for the job first, with a table of each one, the Tokio crates it replaces
  and how it measured against them; then crates that need no runtime; then a Tokio crate
  over `giong_compat::Compat` only for a protocol giong has no crate for; and how to spot a
  crate that needs the Tokio runtime. `AGENTS.md`, `llms.txt` and giong-compat's README
  and crate docs say the same, and no longer call the giong crates faster than the same
  protocol through `Compat`, which was never measured.
- **giong-web** (**behaviour change**): `Logger` and `Trace` now record a request that is
  dropped before its response is ready: the client reset its HTTP/2 stream, or a `Timeout`
  layered outside them gave up. Before, such a request left no log line at all and its span
  ended without an event. `Logger` writes a line with `"event":"request cancelled"`,
  `"status":null`, `"bytes":null` and the time until the drop in `duration_us` (nginx logs
  the same case as `499`); `Trace` ends the span with a `request cancelled` event at
  `INFO`. Found by the service built from the documentation alone (F16).
- **giong-mcp**: a worker blocked inside the task giong-http spawns for a connection is now
  reported as a request handler on that connection, with what to look for, instead of only
  the spawn location in giong-http's `src/server.rs`; `profile`'s note and the README say
  that this location holds the time of every request handler. giong cannot yet name the
  handler or route (F2; a request label in `giong::observe` is a 1.x addition).

### Fixed

- **giong-postgres**, **giong-mysql**: conversion errors name Rust types as they are
  written in code (`String`, `Option<String>`), not as `alloc::string::String`, and put
  `an` before a vowel sound (`an integer`, `an i32`; it was `a integer`, `a i32`) (F15).
- **giong-web**: the `cause` of a logged error no longer repeats a source that the error
  above it already shows: a PostgreSQL statement timeout printed the server's message twice
  (F15).
- **giong**: the `Debug` form of an error wrapped from a companion crate, which is what
  `main` prints when it returns one, shows the message once and leaves out an empty `fix`
  (F15).

## [0.7.0] - 2026-11-15

The API freeze for 1.0: the decisions that the 0.6 reviews, and a service an AI agent built
from the 0.6.0 documentation alone, left open, settled. Every item and the reason for each
choice is in [docs/reviews/2026-11-api-freeze.md](docs/reviews/2026-11-api-freeze.md),
with what was kept as it is and what can be added in 1.x without breaking anything. Code
written for 0.7 is meant to build unchanged on 1.0: from here on, `cargo-semver-checks`
checks every change against 0.7.0, and a break before 1.0.0-rc.1 comes only from what
real use in a service turns up.

Changes that break code written for 0.6, by crate; each is marked **Breaking:** below and
says how to migrate:

- **giong**: `bind` refuses an address that another process holds, even one shared with
  `SO_REUSEPORT`; `bind`, `bind_balanced`, `UdpSocket::bind` and `UdpSocket::connect` take IP addresses only
  and refuse a host name with `GIONG-E0100`; `UdpSocket::bind` no longer sets
  `SO_REUSEADDR`; `giong::stats()` is `giong::observe::worker_stats()`.
- **giong-http**: `Request::version_minor` is removed, and `Server::max_connections`
  defaults to 10,000 connections per `serve` call instead of no limit.
- **giong-tls**: `TlsStream::recv` returns `Received`, which derefs to `&[u8]`.
- **giong-postgres**: `Tls` is `#[non_exhaustive]`.
- **giong-mysql**: `insert` returns `Option<u64>`, `None` when no id was generated.
- **giong-redis**: `Tls` and `Value` are `#[non_exhaustive]`, and `mget` takes one type
  parameter.
- **giong-mcp**: `McpServer::url` returns `Option<String>`.

`giong-web` and `giong-compat` have none. Also fixed: giong-mcp's `overview` reported every
worker of a quiet service as fully busy. This release has no benchmark run of its own: the
numbers in the README are those of 0.6.0 and of 0.5.0's bare-metal pass.

### Added

- **giong**: `observe::worker_stats()` and `observe::WorkerStats`, the counters of the
  current worker (live tasks, tracked and in-flight operations, receive buffers, timers),
  documented and `#[non_exhaustive]`. They were `giong::stats()` and `giong::Stats`,
  hidden from the documentation, which the tests of every crate already used to check
  for leaks.
- **giong-http**: `Handler` is implemented for `Rc<H>`, so one handler (a giong-web `App`
  with its pools) can serve a plain port and a TLS port: `let app = Rc::new(app);` and a
  clone for each `serve`. Streaming routes keep streaming, which a closure around the
  handler silently turned off.
- **giong-http**: error code `GIONG-E1119` (`Code::HttpInvalidResponse`) for
  `Response::try_header` and `Response::try_new`, which used `GIONG-E1101`, a code whose
  page is about the client.
- **giong-tls**: `Received`, what `TlsStream::recv` returns (see Changed).

### Changed

- **Breaking:** **giong**: `TcpListener::bind`, `TcpListener::bind_balanced` and
  `UdpSocket::bind` refuse an address that a socket of another process holds, with
  `AddrInUse`, even when that socket shares its port with `SO_REUSEPORT` as giong's own
  do. A service started twice by mistake used to come up twice and split the
  connections (or datagrams) between the two processes. Workers of one process still
  share a port. To share one between processes on purpose, create the sockets yourself
  and pass them to `from_std`. A dropped listener's port can be bound again at once.
- **Breaking:** **giong**: `TcpListener::bind`, `TcpListener::bind_balanced`,
  `UdpSocket::bind` and `UdpSocket::connect` take giong's `net::ToSocketAddrs` with IP
  addresses only, instead of the standard library's trait. A host name
  (`"localhost:8080"`) is refused with `GIONG-E0100`, which says what to write instead:
  the standard library looked it up with a blocking `getaddrinfo` on the worker, outside
  giong's resolver, and `localhost` can mean `127.0.0.1`, `::1` or both. Write the IP
  address, or resolve the name first with `net::lookup_host`. The module no longer has two
  traits named `ToSocketAddrs`. `SocketAddr`, `(IpAddr, u16)`, `&str`, `String`,
  `(&str, u16)` and slices, arrays and `Vec`s of `SocketAddr` implement giong's trait, so
  most calls build unchanged; a function generic over `std::net::ToSocketAddrs` that
  passes its argument on bounds it by `giong::net::ToSocketAddrs` instead.
- **Breaking:** **giong**: `UdpSocket::bind` sets `SO_REUSEPORT` only, not `SO_REUSEADDR`
  as well: with both, a socket of any user that set `SO_REUSEADDR` could bind the port
  and receive its datagrams.
- **Breaking:** **giong**: `giong::stats()` and `giong::Stats` are now
  `giong::observe::worker_stats()` and `giong::observe::WorkerStats` (see Added).
- **giong**: `TcpStream::send_with_control` is hidden from the documentation and outside
  the semver promise: its control bytes are Linux's layout. It stays for `giong-tls`.
- **giong**: error messages link to the error pages of the release that raised them
  (`blob/vX.Y.Z/docs/errors/…`) instead of `main`, which a binary kept for years would
  otherwise point at as the pages change.
- **giong**: the docs of `Sleep` say that it is `Send` on purpose, and stays so.
- **Breaking:** **giong-http**: `Request::version_minor` is removed; `Request::version`
  tells every version apart (it reported `1` for HTTP/2): `req.version_minor() == 0` is
  `req.version() == Version::Http10`.
- **Breaking:** **giong-http**: `Server::max_connections` defaults to 10,000 connections
  per `serve` call (per worker), not unlimited, so that a worker's memory is bounded by
  default. Clients past the limit wait in the listen queue. A worker that holds more
  long-lived connections (event streams, WebSockets) sets
  `Server::new().max_connections(n)`.
- **giong-http**: `Response::header` and `Response::try_header` take the value as
  `impl AsRef<str>`, so a `String` from `format!` needs no `&`.
- **giong-web**: `json(status, value)` with a status outside `200..=599` returns an
  internal error (`500`, with the cause in the log) instead of panicking.
- **Breaking:** **giong-tls**: `TlsStream::recv` returns `Received` instead of
  `Vec<u8>`. It derefs to `&[u8]`, can be sent on as it is (`tls.write_all(data)`), and
  `into_vec()` gives the `Vec`. The type leaves room to hand over kernel TLS's receive
  buffer without a copy later without breaking anyone.
- **Breaking:** **giong-postgres**, **giong-redis**: `Tls` is `#[non_exhaustive]`, as
  giong-mysql's already was, so that ways to check a server can be added; a `match` on it
  needs a `_` arm.
- **giong-postgres**: the `FromSql` docs promise that the list of types read in binary
  does not change within 1.x.
- **Breaking:** **giong-mysql**: `insert` returns `Result<Option<u64>, Error>`: `None`
  when the statement generated no `AUTO_INCREMENT` id, where it used to fail with
  `ErrorKind::RowCount` after the rows were written, so code that retried on errors wrote
  them twice.
- **Breaking:** **giong-redis**: `Value` is `#[non_exhaustive]`, so that a reply type
  added to RESP later is not a breaking change; a `match` on it needs a `_` arm.
- **Breaking:** **giong-redis**: `mget` has one type parameter, the result:
  `mget::<Vec<Option<String>>>(&keys)`, not `mget::<Vec<Option<String>>, _>(&keys)`.
- **Breaking:** **giong-mcp**: `McpServer::url` returns `Option<String>`, `None` on a Unix
  socket, for which it used to return `unix:/path/mcp`, which no MCP client understands.
- **giong-tls**: a certificate refused because it is marked as a certificate authority says
  so, and how to make one that is not. A self-signed certificate from `openssl req -x509`
  is marked that way unless told otherwise; curl accepts it once trusted and rustls does
  not, and the error (`GIONG-E2004`) showed only rustls's debug value,
  `Other(OtherError(CaUsedAsEndEntity))`, with a fix that told the reader to trust the
  certificate they had already trusted. The example API's README, giong-tls's README and
  the E2004 page now give the `openssl` command with `basicConstraints=critical,CA:FALSE`.
- **Docs**: the gaps found by building a service from the published 0.6.0 documentation
  alone. The README has a table for someone coming from Tokio (what takes the place of
  `tokio::spawn`, `join!` and `select!`, `spawn_blocking`, `Arc<Mutex<..>>`, `tokio::sync`,
  `interval` and `ctrl_c`), and `llms.txt` its short form. `examples/rest-api`, the one
  whole service, is listed in `llms.txt`, in `llms-full.txt` and on the site. giong-http's
  README says when a handler's future is dropped (a reset HTTP/2 stream, a timeout, the
  end of a shutdown's grace period) and when it is not (a closed connection), and how to
  serve one handler on two listeners. giong-web's README no longer says that every error
  is problem+json: the `413`, `431` and `400` that giong-http answers before a request
  reaches the app have an empty body and no log line, and a statement timeout is a `500`,
  not a `503`; it also says how to split one prefix over several routers. giong-postgres's
  README no longer says that any column can be read as a `String`, and says that
  `Pool::get` can take every connection and that the pool's check for session changes
  does not see inside functions such as `set_config`.

### Fixed

- **giong**: a dropped UDP socket no longer takes a share of the datagrams meant for a
  socket bound to the same port right after it, during the moment before its close
  reaches the kernel.
- **giong**, **giong-mcp**: a worker with nothing to do no longer reads as fully busy.
  `Pulse::idle` grew only when a sleep ended, so a worker asleep for a minute had no idle
  time to show for it until it woke, and giong-mcp's `overview`, which takes the busy share
  from that figure, reported `busy: 1.0` for every worker of a quiet service (the
  `workers` tool wakes the workers to ask them, and showed 0). The sleep in progress now
  counts: for a sleeping worker `Pulse::idle` grows with the clock, and a later reading is
  never lower than an earlier one. The cost on the worker is unchanged, two clock reads per
  sleep.

## [0.6.0] - 2026-11-15

The first round of reviews before 1.0, fixed. Every crate was reviewed from its code, with
passes of their own over the `unsafe` code and over security, and this release holds the
fixes and adds no feature beyond what they needed. Among them: memory a peer could make a
service hold (HTTP/2 answers and request bodies, Redis replies, giong-mcp batches), session
state that crossed between tasks in the PostgreSQL and MySQL pools, a worker frozen for 18
seconds by one DNS answer, writes lost at the TLS 1.2 record limit, a path traversal
through giong-web's catch-all parameters, descriptors leaked by cancelled opens, and
undefined behaviour in the file and UDP paths that Miri found (nothing miscompiled; Miri
now runs in CI). `giong-mysql` now works with MariaDB 10.6 and later, which it could not
connect to before. The reviews were done by the project's AI agents, not by an outside
auditor, and the findings that need a decision about the API wait for the API freeze
before 1.0.

Three of the bugs fixed here are in 0.5.0 and worth knowing about for anyone who runs it.
There is no 0.5.1; the fixes are in this release only.

- **HTTP/2 downloads to Go clients.** `giong-http`'s server took a client that reads fast
  for a flood: Go's `net/http` was sent GOAWAY (`GIONG-E1117`) after about 500 answers of
  8 KiB on one connection, and again on each new one. curl, h2load, Node.js and
  giong-http's own client were not affected; browsers were not tested. On 0.5.0,
  `Server::http2(false)` avoids it.
- **Kernel TLS on Linux 6.14 and newer.** With kernel TLS turned on (it is off by
  default), a TLS 1.3 connection could stop receiving with `GIONG-E2011` when the peer
  split a handshake message, a session ticket for example, over several records. It
  fails closed: the connection ends with that error.
- **`TcpListener::bind` on Linux 6.0.16 to 6.0.19.** Those four kernels report success
  for a TCP bind to an address in use and leave the socket unbound, so a listener asked
  for a busy `127.0.0.1:8080` came up on another port of every interface (`0.0.0.0`)
  instead of failing. giong now checks the port it got and fails with `AddrInUse`.
  6.0.15 and older and 6.1 and later return the error themselves.

Changes that break code written for 0.5, by crate; each is marked **Breaking:** below and
says how to migrate:

- **giong**: `JoinError` is `#[non_exhaustive]`, and `try_recv` on the `mpsc` receivers
  returns a `Result`.
- **giong-http**: a request whose target is a whole URL must name the host its `Host`
  header names.
- **giong-web**: `Req::param` refuses dot segments, NUL and `/`; `Req::query_param` and
  `Req::query` refuse a repeated key and a bad escape; `Sink` is `#[non_exhaustive]`;
  request ids are 32 hexadecimal digits instead of 20.
- **giong-tls**: `write_all` takes any buffer giong can send, `from_pem` no longer offers
  ALPN `http/1.1`, and `with_roots` with an empty store fails with `NotFound`.
- **giong-postgres**: `Config::statement_timeout` takes an `Option`, the pool refuses
  statements that change the session, and a pooled connection's `CancelToken` stops
  working when the connection goes back.
- **giong-mysql**: `Tls` is `#[non_exhaustive]`, `ssl-mode=VERIFY_CA` needs `ssl-ca` and
  no longer checks the host name, the pool refuses statements that change the session,
  and `Config::session_variable` refuses the variables the crate sets itself.
- **giong-redis**: `ToArg::write_arg` replaces `ToArg::with_bytes`.
- **giong-mcp**: a TCP server needs a token, and `start_from_env` returns `FromEnv`.

`giong-compat` has none. Some defaults changed without breaking a build: the number of
workers follows a container's CPU quota, `giong-mysql` caches 64 statements per connection
instead of 256 and refuses servers older than MySQL 8.0 and MariaDB 10.6, `giong-redis`
counts a reply's elements against `max_reply_size`, and an HTTP/2 request body larger than
about 5 KiB waits one round trip for more window.

The two small losses that 0.5.0's bare-metal pass found came from zero-copy send, which
had made every TCP write future larger, and most of both is taken back: an idle HTTP/2
connection costs 4.33 KiB (4.55 in 0.5.0, 4.30 before zero-copy send), and a small request
over HTTPS runs 15,618 instructions in the server (15,715 in 0.5.0, 15,571 before). These
are measured on a 4-core virtual machine (`bench/results/instructions/`). This release
has no bare-metal run of its own: the two machines of the 0.5.0 pass are no longer
rented, so the bare-metal numbers in the README are those of 0.5.0.

### Added

- **giong-http**: `Server::http2_prior_knowledge(false)` keeps HTTP/2 to TLS connections
  that choose it through ALPN, so that a plain port behind an HTTP/1.1 proxy speaks only
  HTTP/1.1. `Server::http2(true)` used to turn on both, and still does by default.
- **giong-http**: `Response::try_header` and `Response::try_new`, the forms of
  `Response::header` and `Response::new` that return an error instead of panicking on a
  header name or value that is not valid (a line break that would split the response)
  or a status outside 200 to 599, for values that come from the request: a redirect
  target from a decoded query parameter, a file name in `Content-Disposition`. The error
  is a `giong::error::Error` with the code `GIONG-E1101` (`Code::HttpClientRequest`, the
  code giong-http already gives a message that cannot be sent as written). `header` and
  `new` are unchanged and their documentation points to the new forms.
- **giong-web**: `Error::from_status(status, code, detail)` and `Error::try_with_header`,
  forms of `Error::new` and `with_header` that never panic, for a status or a header
  value that comes from an upstream service or the request: a status outside
  `400..=599` becomes `502` with the one given in the logged cause, and an invalid header
  gives the error back without it. The docs say which form takes which values, and
  explain `giong_web::json` (serializes a value) against giong-http's `Response::json`
  (takes JSON already written).
- **giong-tls**: a fuzz target, `ktls_records`, for what kernel TLS reads of the peer's
  records outside the kernel (the record framing during the handshake, and handshake
  messages after it), in the nightly fuzz workflow; a unit test runs the same checks on
  3,000 random streams. 1.65 million inputs ran without a failure when it was added.
- **giong-postgres**: `Pool::idle_timeout` (10 minutes by default) closes connections
  left unused, and `Pool::max_lifetime` (30 minutes, less up to 10% so that connections
  opened together are not replaced together) replaces old ones once no statement uses
  them. A connection whose server refused a write because it is a standby (`25006` while
  `in_hot_standby` is on, as after a failover that kept the old primary up) is replaced
  too. `PoolStats::recycled` counts them. Connections used to live until the server or
  the network closed them.
- **giong-postgres**: `Config::require_auth(&[AuthMethod])`, and `require_auth` in a URL
  with libpq's method names, accept only the authentication methods listed, so that
  without TLS an impostor cannot ask for MD5 instead of SCRAM or let the client in without
  asking. `DbError::routine` gives the server's routine field.
- **giong-mysql**: MariaDB 10.6 and later. Every connection to MariaDB used to fail with
  `GIONG-E3101`, on the session's `max_execution_time`, which MariaDB does not have.
  MariaDB is told apart by its version string (`5.5.5-10.11.14-MariaDB`, `11.4.4-MariaDB`);
  the handshake asks for `utf8mb4_general_ci`, since MariaDB has no `utf8mb4_0900_ai_ci`,
  and the statement timeout is set as `max_statement_time`, which MariaDB applies to every
  statement, writes and DDL included. MySQL before 8.0 and MariaDB before 10.6 are
  refused before logging in, naming the versions supported (`ErrorKind::Connect`). The
  integration tests run on MySQL 8.0.46 and MariaDB 10.11 locally, and CI adds MariaDB
  10.6, 10.11, 11.4 and 11.8 to MySQL 8.0, 8.4 and 9.1. MariaDB's `client_ed25519` login
  is not supported.
- **giong-mysql**: `Tls::verify_ca(pem)` checks the server's certificate against the given
  authorities but not against the host name, for the certificates MySQL generates when
  it is installed, which name no host
  (`MySQL_Server_<version>_Auto_Generated_Server_Certificate`) and so could not be used
  with any mode before. The chain, the validity period and the key usage are still
  checked: a certificate of another authority, an expired one, or the authority's own
  certificate offered as the server's are refused.
- **giong-mysql**: `Client::reset_session`, which resets the session the way the pool does
  when a connection comes back, and three `PoolStats` fields: `draining` (connections set
  aside for tasks waiting in `get`), `resets` and `statement_limit_errors` (prepares the
  server refused for `max_prepared_stmt_count`).
- **giong-mysql**: a fuzz target, `session`, that runs a client with queued statements,
  batches, transactions, dropped futures and a pool's sharing rules against a server
  made of the fuzzer's bytes, in memory, and checks that every request ends, that nothing
  is left in flight, and that what the client wrote is whole packets of known commands.
  590,000 runs in 5 minutes found no crash. CI fuzzes it with the other targets.
- **giong-redis**: a fuzz target for the connection's reply matching (`connection`, in
  `giong-redis/fuzz/`, and a randomised test): commands of every shape, dropped waiters
  and passed deadlines, with push messages, attributes and replies over the limit among
  the replies, which arrive cut anywhere; every command must get its own replies. The
  reply reader's fuzz inputs now carry attributes, and its results are checked against a
  reading with no limit.
- **giong-mcp**: `Config::allow_unauthenticated()`, the explicit way to serve TCP without a
  token; `McpServer::unix_path()`; the `FromEnv` that `start_from_env` returns; error codes
  `GIONG-E1303` (`McpBind`: the address cannot be listened on, with the address and
  `GIONG_MCP` in the message; the kernel's error kind is kept), `GIONG-E1304`
  (`McpNoToken`) and `GIONG-E1305` (`McpBadToken`). Each tool declares the shape of its
  answer as an `outputSchema`, and the README states that this JSON follows the crate's
  semver from 1.0. A cargo-fuzz target, `request`, sends any bytes through the server's
  checks and JSON-RPC dispatch, in CI with the other targets.
- **Verification**: fuzz targets for the core crate (`fuzz/`): `dns_response` (DNS answers,
  up to 64 KiB, with a 2-second limit per input so that a slow answer counts as a failure)
  and `resolv_conf` (`/etc/resolv.conf` and `/etc/hosts`), in the nightly fuzz workflow.
- **Verification**: a fuzz target for the HTTP/1.1 client reading a response on a
  connection, `response_body` (in the nightly fuzz workflow): whatever a server sends, in
  whatever pieces, the head and body must be what the bytes hold, the body ending exactly
  where its length, its chunked framing or the close says (or failing with the error
  that framing calls for), and the connection may be reused only when the bytes received
  end exactly at the end of the body. The reading code now takes its bytes through a
  small trait, so the target drives the code the client runs. 100,000 responses run in
  `cargo test`.

### Changed

- **Breaking:** **giong**: `JoinError` is `#[non_exhaustive]`, so that a reason can be
  added without breaking code; a `match` on it needs a `_` arm.
- **Breaking:** **giong**: `mpsc::Receiver::try_recv` and
  `mpsc::BoundedReceiver::try_recv` return `Result<T, mpsc::TryRecvError>` instead of
  `Option<T>`, like `oneshot::Receiver::try_recv`: `Empty` while a sender is alive,
  `Closed` once every sender is gone and the channel is empty. The `Option` could not tell
  the two apart.
- **giong**: the default number of workers follows the CPU quota. It was the number of CPUs
  in the process's affinity mask, which in a container with a CPU limit is every CPU of the
  machine: a Kubernetes pod with `limits.cpu: 2` on a 64-core node ran 64 pinned workers
  that the quota throttled. It is now the smaller of the affinity mask and the quota
  (`std::thread::available_parallelism`), so 2 there. Under such a quota workers are no
  longer pinned by default, since the CPUs are shared with other processes and pinning
  stacked the workers on CPUs 0 and 1; `Builder::pin_cores(true)` pins them anyway.
- **giong**: the panics an agent or a person meets first now carry a code, the cause and
  the fix, like giong's errors: `GIONG-E0011` (a giong function called outside a giong
  runtime, for example on Tokio's executor), `GIONG-E0012` (`block_on` inside a runtime)
  and `GIONG-E0013` (a giong future polled on another worker).
- **giong**: `OpenOptions::custom_flags` ignores the access-mode bits (`O_RDONLY`,
  `O_WRONLY`, `O_RDWR`), as the standard library does: `custom_flags(libc::O_RDWR)` no
  longer turns a read-only open into a writable one. Combinations `open(2)` cannot do (no
  access mode, `truncate` or `create` without `write`, `append` with `truncate`) fail with
  `GIONG-E0203`, which names the option and the fix, instead of a bare `EINVAL`.
- **giong**: `File::allocate` with a length of 0 does nothing and returns `Ok` (it was the
  kernel's `EINVAL`), and a range that ends above `i64::MAX` is refused with `GIONG-E0202`.
- **giong**: the docs of `TcpStream` and `UnixStream` `read`, `write` and `write_all` say
  that they are not cancel safe, and `read` that a buffer with no capacity reads `Ok(0)`.
- **Breaking:** **giong-web**: `Req::query_param` and `Req::query` follow one strict rule.
  `query_param` used to take the first of a repeated key and skip a key that did not
  decode; it now answers `400` (`GIONG-E1205`) for a repeated key it is asked for and for
  a bad escape anywhere in the query string, as `query` did. `query` into a map
  (`HashMap`, `serde_json::Value`) refuses a repeated key instead of keeping the last
  value; a struct still ignores the keys it does not know.
- **Breaking:** **giong-web**: `Sink` is `#[non_exhaustive]`, so that sinks can be added
  without breaking a `match`.
- **Breaking:** **giong-web**: request ids made by `RequestId` are 32 hexadecimal digits
  instead of 20: 64 random bits per process instead of 32, 16 bits for the worker instead
  of 8, then a 48-bit counter. With 32 random bits, two processes of a fleet shared ids
  with even odds after about 77,000 starts, and workers above 256 shared them within a
  process. Code that checks an id's length, or a column sized for it, needs the new one.
- **giong-web**: `Logger` cuts a path or query string longer than 4 KiB in its lines,
  ending `...(+N bytes)`. Sixteen requests with a 64 KiB path filled a worker's 1 MiB
  log buffer, and the lines after them were dropped.
- **giong-web**: the log writer shrinks a worker's buffer back to 64 KiB once written,
  instead of keeping the memory of a burst (up to 1 MiB per worker and stream), and
  removes the buffer of a thread that ended, after writing its last lines, instead of
  keeping one per thread that ever logged.
- **giong-web**: the `Timeout` docs no longer say that every giong operation is safe to
  cancel: dropping is memory-safe, the database and HTTP clients close a connection whose
  request was abandoned, and some I/O (a vectored write, `send_file`) may be cut halfway.
  They show how to limit the work a streaming route does once its body is in, which
  `Timeout` does not cover.
- **Breaking:** **giong-tls**: `TlsStream::write_all` takes any buffer giong can send (`B:
  giong::IoBuf + AsRef<[u8]>`: `Vec<u8>`, `&'static [u8]`, `String`, `Box<[u8]>`,
  `Rc<[u8]>`, `Arc<[u8]>`, ...) and hands it back, as `write_all_vectored` already did.
  Callers that pass a `Vec<u8>` are unchanged.
- **Breaking:** **giong-tls**: `TlsAcceptor::from_pem` no longer offers ALPN `http/1.1`. A
  server that offered it refused, with `no_application_protocol`, every client that
  offered ALPN without `http/1.1` (an h2-only client, any other protocol). Add it with
  `.alpn(&[b"http/1.1"])` where it is wanted; giong-http's `serve_tls` sets its own.
- **Breaking:** **giong-tls**: `TlsConnector::with_roots` with an empty store fails with
  `ErrorKind::NotFound`, as `GIONG-E2001` does everywhere else, instead of `InvalidData`.
- **giong-tls**: `shutdown()` sends the FIN on every path: in the process after a write
  that failed it now closes the TCP side and returns `Ok`, as kernel TLS already did,
  instead of failing before the FIN. After `shutdown()`, a write in the process fails
  with `GIONG-E2008` (`TlsBroken`) instead of reaching rustls.
- **giong-tls**: connections keep their traffic secrets extractable only when they may
  be handed to the kernel (`Ktls::Auto` or `Required` on a kernel with the `tls`
  module), not on every connection of a `Ktls::Auto` configuration.
- **giong-tls**: needs rustls 0.23.33 or newer (was 0.23.27) and libc 0.2.172 (was any
  0.2). Before 0.23.33, rustls allowed a peer 32 `KeyUpdate` messages for the whole life
  of a connection, so a long-lived TLS 1.3 connection whose peer changes keys regularly
  failed with `TooManyKeyUpdateRequests`; from 0.23.33 they are counted only between
  application data. Checked by building and testing with the lowest versions allowed
  (`cargo update -Z direct-minimal-versions`).
- **giong-compat**: the lowest dependency versions it allows are ones it builds and passes
  its tests with (`cargo update -Z direct-minimal-versions`): tokio 1.13 (was any 1.x),
  futures-io 0.3.31 (was any 0.3), and for the tests rustls 0.23.33, the same as
  giong-tls, and hyper 1.6, the first whose header-read timeout reports `is_timeout()`.
- **Breaking:** **giong-postgres**: `Config::statement_timeout` takes `impl
  Into<Option<Duration>>`. `None` sends nothing, leaving the limit to the server or the
  role, which is what PgBouncer needs. `Duration::ZERO` and values above `i32::MAX`
  milliseconds are a `Config` error when connecting; zero used to become 1 ms, and the
  server refused the larger ones.
- **Breaking:** **giong-postgres**: the pool's statement methods refuse statements that
  change the session (`SET` without `LOCAL`, `RESET`, `DISCARD`, `LISTEN`, `UNLISTEN`,
  `PREPARE`, `DEALLOCATE`, `DECLARE`, `LOAD`, `CREATE TEMP ...`) and `COPY ... FROM STDIN`
  before sending them, with `ErrorKind::Statement` (`GIONG-E3011`); `batch_execute` too,
  which still accepts transactions. They belong on a connection from `Pool::get`, or in
  `Config::param`.
- **Breaking:** **giong-postgres**: a `CancelToken` taken from a `PooledClient` stops
  working when the connection goes back to the pool: `cancel()` sends nothing and fails
  with `ErrorKind::Closed`. It used to cancel whatever another task ran on the connection
  by then. Tokens no longer carry the password or the SCRAM keys.
- **giong-postgres**: a `COMMIT` that the server turned into a rollback is still
  `ErrorKind::Db`, now with `code()` `25P02`; it had no code.
- **giong-postgres**: prepared statements are named `__giong_1`, `__giong_2`... instead of
  `g1`, `g2`..., which an application's own `PREPARE` could take; on a name taken all the
  same (`42P05`), the next name is used.
- **giong-postgres**: SCRAM-SHA-256's key derivation (4,096 rounds of HMAC-SHA-256 by
  default, more if the server asks) runs on a thread of its own instead of the worker,
  whose other tasks it stalled, and its result is kept for the next connection with the
  same password, salt and round count.
- **Breaking:** **giong-mysql**: `Tls` is `#[non_exhaustive]`, so that ways to check a
  server (pinning, a client certificate) can be added later; a `match` on it needs a `_`
  arm.
- **Breaking:** **giong-mysql**: `ssl-mode=VERIFY_CA` in a URL now checks the certificate
  against `ssl-ca` and not against the host name, as in MySQL's own client, and needs
  `ssl-ca`; without it, it is an error. `ssl-mode=REQUIRED` with `ssl-ca` does the same.
  `REQUIRED` without `ssl-ca` still checks the certificate and the host name against the
  machine's authorities, which is stricter than MySQL's client (it checks nothing then).
  Both modes used to check the host name, so they could not be used with MySQL's own
  certificates.
- **Breaking:** **giong-mysql**: the pool's shared methods (`Pool::query`, `execute`,
  `insert`...) now also refuse statements that change the session before sending them:
  `SET` (but `SET GLOBAL`), `USE`, temporary tables, `GET_LOCK` and assignments to user
  variables (`ErrorKind::Statement`, `GIONG-E3111`). Other tasks' statements would have
  run in the changed session. A `Pool::batch_execute` that may change the session, and any
  shared statement the server reports changed it (through a trigger or a stored
  procedure), are followed by a reset at once.
- **Breaking:** **giong-mysql**: `Config::session_variable` refuses the variables
  giong-mysql now sets itself: `character_set_*`, `collation_connection`, `names`,
  `autocommit`, `max_statement_time` and `session_track_*`, besides `time_zone` and
  `max_execution_time` as before. `lock_wait_timeout` may be set, and replaces the one
  taken from the statement timeout.
- **giong-mysql**: the statement cache keeps 64 statements per connection by default,
  down from 256. The server's `max_prepared_stmt_count` (16,382 by default) bounds the
  statements of all its clients together: at 256, 64 connections (2 processes × 8
  workers × a pool of 4) filled it, and from then on every prepare on the server failed
  with error 1461, for every application using it. 64 allows 255 connections. When the
  limit is reached anyway, the connection closes its statements that are not in use and
  prepares again, once, and `PoolStats::statement_limit_errors` counts it. Error
  1615 (`NEED_REPREPARE`) now closes the stale statement on the server too, instead of
  only forgetting it.
- **giong-mysql**: a connection taken with `Pool::get()` and given back with `autocommit`
  off is reset, like any other whose session changed, instead of being closed.
- **giong-mysql**: `Pool::get()` sets a connection aside for each waiting task (no new
  shared statement goes on it) and hands it over as soon as the statements already on it
  are answered; tasks are served in order, and when the pool may open more than one
  connection, one is always left to the shared statements. A task in `get` used to wait
  for a connection with nothing in flight, which shared statements could keep from ever
  happening, until the wait timeout.
- **giong-mysql**: the statement timeout also bounds waiting for a table or metadata lock
  (`LOCK TABLES` elsewhere, a running `ALTER TABLE`): it is set as the session's
  `lock_wait_timeout`, rounded up to whole seconds, on MySQL and MariaDB. Such a write
  used to wait as long as the server's default allows: a year on MySQL. On MySQL a
  write that holds its locks and runs long is still not stopped; on MariaDB,
  `max_statement_time` stops it.
- **Breaking:** **giong-redis**: `ToArg` writes through an `ArgWriter`: `fn
  write_arg(&self, out: &mut ArgWriter<'_>)` replaces `fn with_bytes(&self, f: &mut dyn
  FnMut(&[u8]))`. Everything an implementation writes, in any number of pieces, is one
  argument (`out.write(b"session:")` then `self.0.write_arg(out)` sends `session:42`), so
  an implementation can no longer break the framing of a shared connection (see Fixed).
  `ArgWriter` implements `std::fmt::Write` too. To migrate, call `out.write(bytes)` where
  the old implementation called `f(bytes)`.
- **giong-redis**: `Config::max_reply_size` now bounds the memory a reply takes: each
  element counts 48 bytes (the `Value` it becomes) besides its bytes. Counting bytes only,
  an array of 20 million nulls, 57 MiB as sent and so under the 64 MiB default, took
  960 MB once read. A reply of millions of small elements that fit before may now fail
  with `TooLarge` (a million 10-byte members, 17 MB as sent, count for 65 MB): raise the
  limit for such replies.
- **giong-redis**: when 16 MiB of commands are waiting to be written to a connection (the
  server stopped reading, as during a long script), a new command waits for room, and
  fails with `Timeout`, unsent, if none comes within the response timeout. Before, the
  buffer grew without bound, and commands whose callers had given up were sent, and run,
  whenever the server caught up.
- **Breaking:** **giong-mcp**: a TCP server needs a token. Any local process can connect
  to a loopback port, whichever user runs it, so `Config::tcp` without `token` fails to
  start with `GIONG-E1304` unless the code calls `allow_unauthenticated()`; a Unix socket
  needs none. A token must be at least 16 characters a bearer token can carry:
  `token("")`, or `GIONG_MCP_TOKEN` set but empty, is refused with `GIONG-E1305` instead
  of quietly turning authentication off. The `Bearer` scheme name is matched in any case
  (RFC 9110).
- **Breaking:** **giong-mcp**: `start_from_env` returns `FromEnv` instead of
  `io::Result<Option<McpServer>>`, and never stops the service: a busy port or a bad
  `GIONG_MCP` is written to stderr and kept in the value, and the service runs without the
  endpoint. `FromEnv` and `McpServer` are `#[must_use]`, so `start_from_env(&h);`, which
  used to print "listening" and stop the server at once, is a warning, and
  `start_from_env(&h)?;` no longer compiles. Remove the `?`.
- **giong-mcp**: a tool's text copy is compact JSON instead of pretty-printed (34% fewer
  bytes for `overview`, 42% for `workers` at four workers), and `profile` is no longer
  annotated `readOnlyHint`, since it makes every worker time its polls while it runs.
  `Config::snapshot_timeout` is at most 10 s.
- **Docs**: `llms.txt` on giong.run links the documentation of the release it names
  (`blob/vX.Y.Z/`, and docs.rs at that version) instead of `main`, which already described
  features no published crate had, so an agent following it wrote code that did not
  compile against what `cargo add` installs. It lists every released crate's README and
  says how to turn giong-mcp on. `llms-full.txt` is new: every crate's README, the
  deployment notes and every error page of the release in one file, read from the tag.
  The commit scopes in AGENTS.md and CONTRIBUTING.md cover every crate.

### Fixed

- **giong**: `TcpListener::bind` to an address in use fails with `AddrInUse` on Linux 6.0.16
  to 6.0.19 too. Those kernels return 1 instead of -1 from bind(2) on a TCP socket whose
  address is taken and leave the socket unbound, which read as success: the listener then
  came up on a free port of every interface (`0.0.0.0:43289` when asked for a busy
  `127.0.0.1:40079`). giong now checks the port the socket ended up on. Other kernels, UDP
  and Unix sockets never had this.
- **giong**, epoll driver: file operations no longer queue behind one that blocks. A burst
  of file operations started while one blocking thread was idle all went to that thread, so
  one open of a FIFO without a writer (or a read from a hung network filesystem) stalled
  every file operation of the process. A thread now starts whenever more jobs wait than idle
  threads can take.
- **giong**: work sent through a `Handle` to a runtime that has stopped, or was dropped
  without running, is cancelled instead of waiting forever: `spawn_balanced` after `run`
  returned, jobs still queued when the last worker stopped, and `spawn_on` to a runtime that
  never ran now resolve to `JoinError::Cancelled`, as documented.
- **giong**: with `shutdown_on_signals`, SIGINT and SIGTERM are seen as long as any worker
  runs. Only worker 0 watched for them, so once its main future had returned the signals
  did nothing and the process had to be killed.
- **giong**: `Cargo.toml` asked for `libc` 0.2, but giong needs 0.2.172 (what socket2 0.6
  needs), so a lockfile holding an older `libc` failed to build. CI now builds and tests the
  core crate with every direct dependency at the lowest version its `Cargo.toml` allows
  (`minimal-versions` job), and a test checks that I/O completes while another task on the
  worker keeps yielding, which io-uring 0.7.0 to 0.7.14 broke before 0.5.0.
- **giong**: a balanced listener could leave a connection in the mailbox of a worker whose
  last balanced listener closed at the same moment, open and unanswered. The hand-over now
  checks under the mailbox's lock and keeps the connection, or gives it to another member.
- **giong**: a DNS answer with a long chain of CNAME records froze the worker. The chain was
  followed by rescanning every record for every name found, in cubic time: one 64 KiB TCP
  answer of 2,300 records held the worker for 18 seconds, with no timer or other task
  running, and whoever controls DNS answers (a resolver, or anyone on the path to it) could
  send one. The chain is now followed from the query name in linear time, and more than 16
  CNAME links is a malformed answer (`GIONG-E0107`), as in other resolvers.
- **giong**: `File::read_at`, `write_at` and `write_all_at` refuse an offset above
  `i64::MAX` with `GIONG-E0202`. io_uring reads `u64::MAX` as "the current file position",
  so such an offset read and wrote wherever that was, on io_uring only (epoll failed with
  `EINVAL`).
- **giong**: a DNS server address where nothing listens gave the kernel's bare "connection
  refused", so a failed `connect("db.internal:5432")` read as if the database refused. It
  is now `GIONG-E0108`, naming the server and the name, with the kernel's error as its
  source. `GIONG-E0104` says when it really applies (an empty `ResolverConfig::nameservers`;
  a `resolv.conf` without servers means `127.0.0.1:53`).
- **giong**: `UdpSocket::read_from` refuses a buffer with no capacity (`Vec::new()`) with
  `GIONG-E0109`, instead of receiving the datagram into it and losing it.
- **giong**: an IP address without a port (`"10.0.0.5"`, `"::1"`) or an IPv6 address
  without brackets (`"2001:db8::1:8080"`) passed as `"host:port"` now gets an error that
  says so and shows the right form, instead of "not a valid host name".
- **giong**: a `File::open`, `File::create` or `OpenOptions::open` whose future was dropped
  after the open started (a timeout, a cancelled request) leaked the descriptor the open
  produced: on io_uring every one (200 of 200 in the new test), on epoll those already
  running. The driver now closes the result of an open nobody collects, on both drivers.
- **giong**: memory the kernel writes into during an operation (the `statx` result, the
  `msghdr` of `UdpSocket::read_from` and `send_to`, the headers of vectored and control
  sends, the address of `connect`, and paths) was reached through a pointer taken before its
  `Box` moved, which Rust's aliasing rules make undefined behaviour (nothing miscompiled,
  but Miri failed on every file test). It now lives in a small owner reached only through a
  raw pointer, and `IoBufMut for Vec<u8>` hands the kernel a pointer valid for the whole
  capacity. So that this stays fixed, CI runs the unit tests and the tests Miri can run
  (files, tasks, channels, timers, `observe`, several workers) under Miri on the epoll
  driver (`scripts/check.sh miri`), and clippy checks that every `unsafe` block and impl
  in giong says why it is sound.
- **giong**: the buffer ring's entries are written field by field through raw pointers.
  The setters of `io_uring`'s `BufRingEntry` take a reference to the whole entry, whose
  last field in entry 0 is the ring tail the kernel reads at any time (nothing
  miscompiled). The `# Safety` sections of `IoBuf` and `IoBufMut` now also say that
  nothing else may write the bytes (for `IoBufMut`, read or write them) while giong holds
  the buffer, which the implementations giong provides already guaranteed.
- **giong**: `observe` grouped tasks by the address of their spawn `Location`, so one call
  site could show up as several entries; it groups by file, line and column.
- **giong**: a stream or listener dropped by code the driver runs (a waker's `wake` or
  `drop`) kept its multishot receive or accept: the kernel kept the socket open, so the
  peer never saw it close, and the driver kept the entry. An operation's future dropped
  there leaked its buffer and its entry. Both are now finished at the next turn of the
  event loop.
- **giong**: a `TcpListener` or `UnixListener` that outlived its runtime (returned from one
  `block_on` and used in the next) leaked the connections io_uring had accepted for it but
  nobody had taken: the descriptors stayed open and the clients waited. The runtime closes
  them, and gives back the receive buffers of every live multishot queue, when it stops.
- **giong**: a failure of `io_uring_enter`, of submitting to the ring or of `epoll_wait`
  that the event loop cannot recover from still stops the runtime, but the panic is now
  coded `GIONG-E0005` and says what the error means: `EBADR` and `ENOMEM` that the kernel
  ran out of memory for completions, anything else that it is worth a report.
- **giong**: on the epoll driver, reading or writing a pipe on standard input, output or
  error through `fs::File` switched the pipe to non-blocking mode, which belongs to the
  pipe and so changed it for the rest of the shell pipeline too (`cat` on the same pipe
  failed with `EAGAIN`). Those pipes are now read and written on the blocking threads, as
  terminals already were; pipes on other descriptors still go through epoll.
- **giong**: an idle HTTP/2 connection costs what it did before 0.5.0's zero-copy send. That
  change made every TCP write future 48 to 88 bytes larger (a wide pointer for the hold,
  and the retry for sockets that refuse zero-copy kept alive across the send), and
  `giong-http` keeps several in each connection, so an idle HTTP/2 connection went from
  4.30 to 4.55 KiB. The hold is now a thin pointer, an operation's driver key is 32 bits,
  and an operation sends the same bytes again with a copy itself when the socket refuses
  zero-copy, so a write of one buffer is 8 bytes larger than before zero-copy send and an idle
  HTTP/2 connection costs 4.33 KiB (5,000 idle connections, 1 worker, RSS, `bench/giong-http`
  with `bench/hold h2-idle`, on a 4-core VM; the bare-metal pass measured 3.99 and 4.21
  KiB before and after). The same change takes back most of the instructions zero-copy
  send had added to each small request: over rustls 15,571 before it, 15,715 with it,
  15,618 now; over plain HTTP/1.1 9,109, 9,242, 9,130 (`/json`, counted by the new
  `bench/instructions.sh`, results in `bench/results/instructions/`). That was the
  largest part of the 2% fewer small HTTPS requests the bare-metal pass measured.
- **Breaking:** **giong-http**: an HTTP/1.1 request whose target is a whole URL (absolute
  form, `GET http://host/path`, which servers must accept) was served whatever its scheme
  (`foo://x/y` too), and its host was ignored: the handler saw `path() == "/path"` and the
  host in `Host`, which could name another one than the URL a proxy in front routed or
  authorised on. Such a target must now be `http` or `https` (in any case), carry no user
  name or password, and name the host the `Host` header names (compared without regard to
  case; a port on one side only is a difference), or the request is answered with `400`,
  as HTTP/2 already did for a `host` that differs from `:authority`. An HTTP/1.0 request
  in absolute form without `Host` is refused too, `*` is accepted only with `OPTIONS`, and
  a target that is none of path, URL, `*` or (with `CONNECT`) `host:port` is refused. The
  path of such a URL now ends where its query starts (`http://h?to=/next` had the path
  `/next`).
- **giong-http**: an HTTP/2 client could make the server hold a whole answer for each of
  its streams. Handlers ran as soon as their requests arrived, and their response bodies
  waited in memory for the client's flow control, with no limit: a client that set its
  window to 0 and opened 100 streams to an endpoint answering 1 MiB made the server hold
  100 MiB per connection for `write_timeout` (5 such connections: 2.8 to 505 MiB of
  resident memory). Handlers now run only while the response bytes a connection holds,
  answered and not sent yet, are within a budget (the larger of `max_body_size` and
  1 MiB); past it the connection's other handlers wait, those already running included,
  until the client takes enough or the stream it does not take is reset. The same test
  now holds 1.1 MiB per connection. A `&'static` body does not count, and a file only for
  the 64 KiB piece of it being sent.
- **giong-http**: pending HTTP/2 request bodies were not bounded by the body budget the
  documentation promised (the larger of `max_body_size` and 1 MiB): every stream could
  send the protocol's 64 KiB whatever the budget, so 100 streams held 6.4 MiB per
  connection (measured: 7.2 MiB, against 1.2 MiB for HTTP/1.1). The server now announces
  a smaller first window (`SETTINGS_INITIAL_WINDOW_SIZE`: half the budget divided by
  `max_concurrent_streams`, 5,242 bytes by default, within 4 and 64 KiB), sets aside the
  first windows of streams that may still open before it grants more, and, until the
  client has acknowledged its settings, refuses (`REFUSED_STREAM`) streams with a body
  beyond what the budget holds at 64 KiB each. A connection now holds at most the budget
  plus 256 KiB (measured: 1.65 MiB). A request body larger than the first window waits
  one round trip for more, as one larger than 64 KiB did before.
- **giong-http**: a handler that panicked took its whole connection down, and over
  HTTP/2 that meant every other request on it, without a GOAWAY. Its request is now
  answered with `500 Internal Server Error`: over HTTP/2 only that stream ends and the
  connection goes on; over HTTP/1.1 the connection closes after the `500` instead of
  being cut without an answer. The same holds for a panic in `Handler::stream_body`.
- **giong-http**: 0.5.0 closed HTTP/2 connections of clients that only read their answers
  fast, with GOAWAY `ENHANCE_YOUR_CALM` (`GIONG-E1117`). A WINDOW_UPDATE that arrived when
  the rest of the answer was already sent, or its stream closed, counted as a frame that
  does no work, of which 1,000 and then 500 a second are allowed. Go's `net/http` client
  gives window back for every 4 KiB it reads, on the stream and on the connection: with
  32 requests at a time on one connection it was cut off after about 2,000 answers of
  2 KiB, 500 of 8 KiB or 30 of 1 MiB, and again on each new connection (it sends the
  requests again, so few failed, but every one of them is a connection lost). Ten such
  WINDOW_UPDATE frames for each DATA frame sent are no longer counted; more than that
  still is a flood. Clients that give window back in larger steps were not affected:
  curl, h2load and Node.js (nghttp2), and giong-http's own client.
- **giong-http**: `Handler::stream_body` said that answering early closes the connection;
  over HTTP/2 only the stream ends.
- **giong-http**: over HTTP/2, a `host` field that names the `:authority` host in another
  case is no longer refused (host names are case-insensitive, and HTTP/1.1 now compares
  the same way), and an `:authority` with a user name or password is (RFC 9113, section
  8.3.1).
- **giong-http**: trailer lines after a chunked body were dropped without being looked at,
  so a line without a colon, with a bare CR in it, or with a name that is not a token
  was accepted, which a proxy in front that ends lines at a bare CR would read
  differently. They are now held to the rules of a header line: the server answers
  `400` (`GIONG-E1113` for a body read as a stream), and the client, which shares the
  decoder, fails with `GIONG-E1107` (`ErrorKind::Protocol`).
- **giong-http**: the errors of a request body read as a stream, and of a response body
  that can no longer be sent, ran their fix into the link after it ("... the limit
  `Handler::stream_body` returns See https://..."): their fixes now end with a full stop.
- **Breaking:** **giong-web**: `Req::param` refuses with `400` (`GIONG-E1205`) a value
  that once percent-decoded has a `.` or `..` segment (sent as is or as `%2E%2E`/`..%2F`;
  giong-http does not remove dot segments), a NUL, a `/` in a one-segment parameter, or,
  for a catch-all, a leading `/`. `/files/{*path}` joined to a directory was a path
  traversal. The new `Req::param_raw` gives the value as sent, unchecked, for the route
  that wants it.
- **giong-web**: a handler or middleware that panicked took its connection down with no
  response, no log line and no request id, and over HTTP/2 every other request on that
  connection with it. A panic, in the handler, in a closure before it returns its future
  or in a middleware, is now caught where it happens and answered like any other failure:
  `500` problem+json with `GIONG-E1210`, whose logged cause is "the handler panicked:
  ..." or "a middleware panicked: ...", so `Logger`, `Trace` and `RequestId` see an
  ordinary error response. A header value from the request that makes
  `Response::header` panic (`%0A` in a query parameter) is one such case.
- **giong-web**: middleware layered on a nested router never saw the requests giong-web
  answers by itself, so `Cors` on the router nested at `/api` never answered a preflight
  (browsers then blocked every JSON or authenticated cross-origin call to those routes),
  and errors under the prefix had no `Access-Control-Allow-Origin`. A CORS preflight now
  runs through the middleware of the route its `Access-Control-Request-Method` would go
  to; another automatic `OPTIONS` or a `405`, through those of the first route at the most
  specific path that matches; a `404`, through those of the router nested at the most
  specific prefix of the path (the outermost router's elsewhere, as before).
- **giong-web**: `Allow`, in a `405` and in the automatic answer to `OPTIONS`, named the
  methods of the most specific matching path only, though the method picks among every
  path that matches (`DELETE /users/me` goes to `DELETE /users/{id}`). It now lists every
  method that would route to the URL. The rule is now in the README.
- **giong-web**: the docs of `Req::json` showed a `&str` field, which serde can only lend
  when the string needs no unescaping, so valid JSON with `\"` or `\u00e9` (and a query
  value with `+` or `%XX`) was answered `422`/`400`, blaming the client. The examples now
  use `String` or `#[serde(borrow)] Cow<'a, str>`, and such a failure is a `500` whose
  logged cause (`GIONG-E1213`) says to use one of them.
- **giong-web**: `?` looked for a giong code in the top error only, and read it from the
  message of any error, `io::Error` included. A giong error wrapped in an application's
  error type (a pool timeout inside a `RepoError`) was a `500` instead of a `503`, and an
  upstream's message relayed in `io::Error::other("GIONG-E1111: ...")` was a `413`. The
  code is now looked for down the whole `source()` chain, by type for giong's own errors
  and by message only for the companion crates' error types, never in an `io::Error`'s
  text.
- **giong-web**: `Compression` answered `HEAD` without `Content-Encoding: gzip` and with
  the uncompressed `Content-Length`, while `GET` got the compressed ones; RFC 9110 asks
  for the same header fields. `HEAD` is now compressed like `GET`, and the server sends
  the compressed length without the body.
- **giong-tls**: in the process, a TLS 1.2 AES-GCM connection whose key had sent 2^24
  records went on returning `Ok` from `write_all` while rustls dropped the data and sent
  `close_notify` in its place, so the peer saw a clean close and part of the data was
  lost. The write that meets the limit now fails with `GIONG-E2012`, as under kernel
  TLS, and so does every later one.
- **giong-tls**: in the process, two tasks writing at once could interleave their records
  on the wire (2 MiB from two writers arrived in four pieces). Each write now holds the
  send side until it is all sent, as under kernel TLS; a `flush` waiting behind a writer
  lets that writer carry its records.
- **giong-tls**: each stream kept its outgoing record buffer at its largest size for its
  whole life, about 64 KiB per connection after any write of 64 KiB or more. A buffer
  larger than 16 KiB is now dropped once sent: 50 connection pairs keep 29 KB each after
  a 1 MiB write, against 95 KB before (`tests/memory.rs`).
- **giong-tls**: kernel TLS fails the connection with `unexpected_message`, as rustls
  does, when the peer sends another record in the middle of a handshake message split
  over records (RFC 8446, 5.1), instead of accepting it.
- **giong-tls**: the handoff to kernel TLS tracks record boundaries from the bytes as
  they arrive, instead of reading record headers back from the buffer that rustls
  decrypts and joins in place. A peer that cut a message after its `Finished` over
  three or more records could make the handoff read once too often or fail with "record
  larger than TLS allows". Tested with a peer that cuts its records to 32 bytes.
- **giong-tls**: on Linux 6.14 and newer, a TLS 1.3 connection in the kernel could fail
  with `GIONG-E2011` ("the kernel waits for new TLS keys") when the peer split a
  handshake message over records, a session ticket for example. Those kernels take every
  handshake record whose first byte is 24 for a `KeyUpdate` and receive nothing more
  until they get keys, and a later piece of a split message starts with 24 once in 256
  times. giong-tls, which joins the messages, now gives the kernel its keys back at the
  sequence number it has reached when no `KeyUpdate` came, and the connection goes on.
  Found by the test with a peer that cuts its records to 32 bytes, which failed once in
  CI; a new test cuts a ticket so that it happens every time.
- **giong-tls**: the docs say that `Ktls::Auto` can still fail with `GIONG-E2010` if the
  kernel refuses keys after the handshake (rustls has handed them over by then), that
  only one task may receive at a time, and that `tcp()` is for addresses and socket
  options only.
- **giong-compat**: on the epoll driver, `poll_write` with a full buffer could return
  `Pending` after the send it waited on finished on that same poll, so no operation held
  the task's waker (hundreds of times in 2 GiB over a Unix socket). Only the epoll
  driver's own waker list woke the task again. A write now waits for the send in flight
  before starting the next one, so every `Pending` leaves a send holding the waker.
- **giong-compat**: on io_uring, an idle stream kept its last send buffer (up to the
  64 KiB write buffer, as the 0.5.0 README warned). It now drops the buffer when a send
  finishes, so an idle stream holds none again; `tests/memory.rs` checks that it holds
  less than 1 KiB on both drivers.
- **giong-compat**: a write made while a TLS shutdown is in progress fails at once with
  `GIONG-E1402` instead of being accepted and then dropped, and a shutdown that failed
  keeps failing (`GIONG-E1401`) instead of returning `Ok` the second time.
- **giong-compat**: `consume` with nothing buffered is ignored, as in std's and Tokio's
  `BufReader`, instead of panicking in debug builds.
- **giong-compat**: tests for what the review found untested: a seeded cancellation
  stress test (`tests/cancel.rs`), hyper's HTTP/2 client and server over `Compat` with a
  giong executor, and `Compat` over kernel TLS. `scripts/valgrind.sh` runs the `compat`
  and `memory` suites too.
- **giong-postgres**: session state made on a connection from `Pool::get` (`SET`,
  `SET ROLE`, temporary tables, advisory locks, `LISTEN`, open cursors, an SQL-level
  `PREPARE`) stayed on it when it went back to the pool, and reached the statements of
  other tasks and the next `get`. A connection that was used now comes back with its
  session reset (`SET SESSION AUTHORIZATION DEFAULT; RESET ALL; CLOSE ALL; UNLISTEN *;
  SELECT pg_advisory_unlock_all(); DISCARD TEMP; DISCARD SEQUENCES`, plus `DEALLOCATE ALL`
  after a `PREPARE`), pipelined ahead of the next statement, so nobody waits a round trip
  for it; settings given to `Config` survive it, and a connection whose reset fails is
  closed.
- **giong-postgres**: `Pool::get` could wait until it timed out while the shared
  statements of other tasks kept every connection busy. Tasks waiting in `get` are now
  served in the order they came, and shared statements stop using a connection while a
  `get` waits for it (all but one, when the pool has room for two). A pooled connection
  carries at most 1024 statements at a time; past that, the statement methods use another
  connection or wait for room.
- **giong-postgres**: connecting through PgBouncer failed, because it refuses the
  `statement_timeout` sent when connecting, and the README's advice for it
  (`statement_cache_capacity(0)`) was wrong. The error now says to call
  `Config::statement_timeout(None)` and set the limit with `ALTER ROLE` (PgBouncer's
  `track_extra_parameters` accepts the setting without applying it), and the README says
  that prepared statements through PgBouncer in transaction mode need PgBouncer 1.21 or
  later with `max_prepared_statements`. CI tests both through PgBouncer.
- **giong-postgres**: after a schema change under a cached statement, its next run failed
  once on each connection, and on a server whose messages are not in English
  (`lc_messages`) every run failed, for good. Stale statements are now recognised by
  SQLSTATE and the server's routine, prepared again and run once more, so the caller sees
  no error; inside a transaction, which the error has aborted, that one run still fails.
- **giong-postgres**: a notice or notification larger than `max_result_size` closed the
  connection with a message asking whether the server was really PostgreSQL. It is now
  skipped, and an error message that large fails only its statement, with
  `ErrorKind::TooLarge`.
- **giong-postgres**: compiles on systems other than Linux (`TCP_USER_TIMEOUT` is set on
  Linux only), ahead of the macOS milestone.
- **giong-postgres**: CI also runs the tests against PostgreSQL 18, and a new fuzz target,
  `session`, plays a server that answers a connection's requests with arbitrary bytes.
- **giong-mysql**: text could be stored in the wrong character set without an error. The
  character set was asked for only by the handshake's collation id (255,
  `utf8mb4_0900_ai_ci`), which a server that does not know it (MariaDB up to 11.4.4) or
  ignores it on purpose (MySQL with `skip-character-set-client-handshake`) replaces with
  its own default. With a latin1 default, UTF-8 was stored double-encoded: giong-mysql
  read its own text back unchanged, while every other client, `CHAR_LENGTH`, `LIKE` and
  sorting saw it corrupt. The session now runs `SET NAMES utf8mb4` and checks the
  character sets in the same round trip, refusing to connect when something such as a
  proxy has undone it (`ErrorKind::Connect`).
- **giong-mysql**: a transaction could commit part of its work. With
  `innodb_rollback_on_timeout` on, a lock wait timeout (error 1205) rolls the whole
  transaction back, and so does a full lock table (1206), but the client treated only a
  deadlock (1213) that way: the statements after it ran under autocommit, and `commit()`
  succeeded. The client now reads `innodb_rollback_on_timeout` when connecting and treats
  1205 like 1213 when it is on, and 1206 always. After any other error in a transaction
  (a Galera conflict, say), it asks the server whether the transaction is still open (a
  `COM_PING`, whose answer carries the status flags) before sending anything else. A
  transaction the server ended refuses its next statements and its `commit()`.
- **giong-mysql**: a statement given up inside a transaction (its future dropped, by a
  timeout say) still ran before `COMMIT`, so `commit()` committed work the application
  believed undone. The transaction is now marked, and its next statements and `commit()`
  fail; dropping it rolls it back.
- **giong-mysql**: a result announcing more columns than a statement can have (65,535) is
  refused (`ErrorKind::Protocol`); a hostile server could make the client keep column
  definitions without end. One large row or statement no longer leaves the
  connection holding buffers its size: past 1 MiB they are given back once idle.
- **giong-mysql**: a server error message that is not UTF-8 is read with replacement
  characters instead of closing the connection. `execute()` on a `SELECT` with a row
  over `max_result_size` no longer fails with `TooLarge`, since it keeps no rows.
- **giong-mysql**: an RSA public key with an exponent below 3 is refused. The
  `TCP_USER_TIMEOUT` setting is compiled on Linux and Android only, and the `_os`
  connection attribute names the system it runs on.
- **giong-mysql**: `insert()`'s error when no id was generated says that the statement ran
  and must not be run again, and its documentation says so.
- **giong-redis**: a `ToArg` that called its callback twice (a typed key written as a
  prefix, then an id) or not at all made the command methods (`get`, `set`, `hget`...)
  send one argument more or fewer than the count in front of them. Redis ran the extra
  one as a command of its own, and from then on every task sharing the connection got the
  reply of the command before its own (`GET` of one key returned another key's value)
  until the connection failed. With the new `ToArg` this cannot happen. A `ToArg` that
  panics no longer leaves half a command in the connection's buffer, where the next task's
  command was appended to it.
- **giong-redis**: `Pool::take` failed with `PoolTimeout` whenever the pool was full and
  shared commands kept every connection busy: with 32 tasks sending `GET`s and `max_size`
  1 or 2, after the whole wait, every time. Tasks waiting in `take` are now served in
  order, and a connection is set aside for the first of them: shared commands go to the
  others, and it is handed over once the commands already on it are answered (in
  milliseconds in the same test). Shared commands keep at least one connection unless
  `max_size` is 1.
- **giong-redis**: a pool kept its connections to a server that had become a replica (the
  old primary after a failover keeps them open and answers every write with `READONLY`)
  until they dropped for some other reason. A connection whose server answers `READONLY`
  is now left behind, and closes once the commands on it are answered, so the next
  command opens a new one; `Error::is_transient` is true for `READONLY`.
- **giong-redis**: `Pool::wait_timeout(Duration::MAX)` made every command panic (an
  overflow adding it to the clock); it now waits as long as it takes.
- **giong-redis**: `PubSub::subscribe`, `psubscribe`, `unsubscribe` and `punsubscribe` took
  the first confirmation of their kind for their own, even one for another channel left
  by a call that was cancelled; they now wait for the one for their channel.
- **giong-redis**: a push message too large to keep, behind an attribute that had not
  arrived whole when the message went over the limit, was taken for the reply to the
  oldest command, and every later reply went to the command after its own. Whether a
  reply is a push message is now decided when its own type is read, behind any
  attributes. Redis and Valkey do not put attributes in front of push messages.
- **giong-redis**: a dropped `Client` kept its read task and its socket until the server
  closed its side, which a proxy that does not pass a half-close on may never do. It now
  closes once the replies to the commands already sent have come, or after the response
  timeout.
- **giong-redis**: a URL whose password holds an unescaped `/` or `?` failed with a
  message quoting a piece of the password as a port, a path or a parameter (`the port
  "pa" in the URL is not a number`); it now says to percent-encode them, and quotes
  nothing.
- **giong-mcp**: "over the last second" figures (`busy`, `polls_per_s`, ...) covered as
  little as 2 ms after an agent called `overview` about a dozen times in a row, since the
  calls' samples pushed the sampler's out of a history kept by count; it is kept by time
  now, and rates need 100 ms of history. A panicking registered source is reported as
  such, with its message, instead of as a stopped worker. Integer arguments sent as `2.0`
  are accepted, as JSON Schema allows. A message with a non-string `method`, or with an
  `id` and neither `method` nor `result`/`error`, gets `-32600` instead of a silent `202`.
- **giong-mcp**: a Unix socket is created with mode `0600` whatever the umask (it was
  `0775` under `umask 002`), bound under a temporary name and linked into place so that it
  is never reachable with looser permissions and never replaces a live socket. Stopping
  removes only the socket this server created, not one a later process bound at the same
  path.
- **giong-mcp**: on Linux 6.0.19 a server asked for a TCP address that was in use started
  anyway, on a free port of every interface: that kernel's `bind` returns 1 instead of an
  error and leaves the socket unbound, which the standard library and socket2 both read
  as success, and listening then picks a port on `0.0.0.0`. The server now checks that it
  listens where it was asked and otherwise fails with `GIONG-E1303`. Found by the 6.0.19
  job in CI; later kernels return the error.

### Security

- **giong-mysql**: a connection taken with `Pool::get()` came back to the shared set with
  its session as the task left it, and every task then ran in that session: a `SET`
  (`sql_mode`, the isolation level, `foreign_key_checks = 0`), a temporary table that
  hid a real one, user variables, `autocommit = 0`, and locks (`LOCK TABLES`,
  `GET_LOCK`) that stayed held until the connection closed. Such a connection is now
  reset when it comes back: `COM_RESET_CONNECTION`, the session settings of `Config`
  again and, when `Config::database` is set, `COM_INIT_DB`, all queued at once with no
  round trip waited for. The reset frees the connection's prepared statements, so it is
  skipped when the connection ran only plain statements (`SELECT`, `INSERT`, `UPDATE`,
  `DELETE`... with no user variable or named lock) and the server's session tracker
  reported no change. Without `Config::database`, a connection whose default database a
  `USE` changed is closed instead, since the reset cannot undo it. A reset that fails
  closes the connection. The server does not report a named lock or a user variable set
  inside a stored function or trigger; the new `Client::reset_session` resets by hand.
  Found in the pre-1.0 review.
- **giong-mysql**: a `CancelToken` opened a new connection to the configured host name,
  which behind DNS round robin or a load balancer could reach another server, and sent
  `KILL QUERY` with a connection id that there belongs to some other session: a
  round-robin proxy in the test stopped another client's statement. The cancel request
  now connects to the address the connection reached (checking the certificate against
  the configured name) and sends `KILL QUERY` only if the server there is the same one
  (`@@server_uuid` on MySQL; host name, port and `server_id` on MariaDB); otherwise it
  fails with `ErrorKind::Connect` and kills nothing. As before, what is stopped is
  whatever the connection runs when the request arrives, which may be the next statement
  in line; the documentation says so.
- **giong-mcp**: any local client could make the service's process run out of memory: one
  254 KiB `POST` holding a JSON-RPC batch of 3,275 `workers` calls was answered with
  14 MB built in memory, and 24 such connections took a 4-worker service from 4 MB to
  2 GB of resident memory (1.9 GB still held afterwards). Now the server speaks HTTP/1.1
  only (an HTTP/2 connection could carry a hundred requests at once) on at most 16
  connections, bodies hold at most 64 KiB, batches at most 16 messages and only for
  clients of MCP 2025-03-26 (later versions removed them), and an answer is at most
  4 MiB, past which the agent is told to ask for less. 64 such connections leave the
  service under 8 MB.

## [0.5.0] - 2026-11-14

HTTP/2, and less work per byte. `giong-http` speaks HTTP/2 as a server and as a client,
through ALPN or with prior knowledge, with the same handlers; it is hardened against rapid
reset, floods and HPACK bombs, `h2spec` passes all 147 cases, and on one core of a
bare-metal server it answers 2.3 to 4.3 times as many HTTP/2 requests as axum. `giong-tls`
can hand a connection to the kernel's TLS after the handshake, and files go out with
`sendfile`: on bare metal a 1 MiB file over HTTPS is served 36% faster than with rustls,
level with nginx. On io_uring, large static bodies leave without a copy on Linux 6.2 and
newer (up to 85% less CPU per request), connections share receive buffers piece by piece
on 6.12 and newer (less than half the memory under load), and bulk receives are no longer
copied out of the pool. `SQPOLL` was tried and left out: on bare metal it served fewer
requests with 73% more CPU per request. The new `giong-compat` gives giong's streams the
Tokio and futures-io I/O traits, so crates such as h2, tokio-rustls and tokio-tungstenite
run on giong. On Linux 6.14 to 7.2, a worker past the locked-memory limit now runs on
epoll and says why (`GIONG-E0010`) instead of stopping the runtime. No change breaks code
written for 0.4, but a stream's `recv` may now return one write of the peer in two pieces.

The release candidate was measured again on the two bare-metal machines
(`bench/results/bare-metal-epyc-4345p/linux-7.0/release-0.5.0/`): on 4 workers giong
served 1.75M requests/s against 1.69M for tuned Monoio and 1.59M for raw Tokio, two
15-minute soaks passed, and nothing moved beyond the 2% noise between runs except two
small losses not explained yet: an idle HTTP/2 connection costs 4.21 KiB where an earlier
build measured 3.99, and giong-http over TLS answers about 2% fewer small requests.

### Added

- **`giong-http`: HTTP/2** (RFC 9113) for the same handlers. Over TLS, `serve_tls` offers
  `h2` and `http/1.1` through ALPN, so browsers get HTTP/2; without TLS, a connection that
  opens with the HTTP/2 preface is served over HTTP/2 ("prior knowledge"), on the same
  port as HTTP/1.1. Each stream is a `Request` like any other, so handlers and `giong-web`
  apps serve HTTP/2 unchanged; `Request::version()` returns the new `Version` (`Http10`,
  `Http11`, `Http2`). Flow control both ways, HPACK with its dynamic table, streamed
  bodies both ways, file bodies (`Body::File`, read in 64 KiB pieces into DATA frames; a
  file shorter than announced resets its stream), `Expect: 100-continue`, trailers, and
  graceful shutdown with a GOAWAY after which the streams in progress finish. A stream
  the client resets drops its handler at once. `Server::http2(false)` serves HTTP/1.1
  only, and `Server::max_concurrent_streams` (default 100) caps the streams of one
  connection. `h2spec` passes all 147 cases over TLS in strict mode, and runs in CI.
- **`giong-http`**: every resource an HTTP/2 client can make the server hold is bounded,
  and a client that overdraws a limit gets a GOAWAY whose debug data carries a code with
  a page in `docs/errors`: `GIONG-E1115` (protocol error), `GIONG-E1116` (rapid reset:
  too many streams reset or refused), `GIONG-E1117` (a flood of frames that do no work:
  PING, SETTINGS, PRIORITY, empty DATA or CONTINUATION, needless WINDOW_UPDATE) and
  `GIONG-E1118` (a header block larger than `max_head_size`, the CONTINUATION flood). A
  header list that decodes larger than `max_head_size` (an HPACK bomb) is answered with
  `431`. Request bodies are received only as fast as the handler takes them, and the
  bodies one connection holds share a budget (the larger of `max_body_size` and 1 MiB)
  instead of growing with the number of streams; a client that stops reading stops
  being read from, and a stream its flow control keeps waiting longer than
  `write_timeout` is reset.
- **`giong-http`**: on one core, HTTP/2 serves 3.8 to 4.4 times the requests per second
  of axum 0.8 (hyper) on small answers and 2.5 to 3.0 times on 8.5 KiB ones, over HTTPS
  and with prior knowledge (502k against 131k for a 27-byte answer over HTTPS). An idle
  HTTP/2 connection costs 4.2 KiB (axum 23.8), one with a request in progress 5.9 KiB
  (23.0), and each further request 1.1 KiB (2.0); an idle HTTP/1.1 connection still
  costs 1.9 KiB. `bench/h2.sh` measures both; results are in `bench/results/h2/`.
- **`giong-http`: HTTP/2 in the client.** `https` connections offer `h2` and `http/1.1`
  through ALPN, and a server that picks `h2` gets every request to its origin on one
  connection, as many at once as it allows (another connection is opened, up to
  `max_connections_per_host`, when it allows no more). `ClientBuilder::http2(false)`
  sticks to HTTP/1.1; `ClientBuilder::http2_prior_knowledge(true)` speaks HTTP/2 to
  `http` URLs (gRPC backends, giong-http's own server). `Response::version()` and
  `StreamingResponse::version()` say which was spoken. What a server can make the client
  hold is bounded by the windows it grants (1 MiB of each response body, 4 MiB on a
  connection, granted again only as bodies are read). A request the server refused
  unprocessed (`REFUSED_STREAM`, or beyond the last stream of a GOAWAY) is sent again
  whatever its method; a dropped request or streamed response resets its stream, and
  the connection carries on. Redirects, decompression, streamed bodies, timeouts and the
  limits work as over HTTP/1.1.
- **`giong-http`**: over HTTP/2, the client on one core sends 2.0 to 2.2 times the
  requests per second of reqwest 0.12 on small answers (251k against 123k over HTTPS)
  and 1.2 to 1.3 times on 8.5 KiB ones. `bench/http-client.sh` measures HTTP/2 over TLS
  and with prior knowledge (`h2`, `h2c`), and tells both clients to speak HTTP/1.1 for
  `http` and `https`.
- **Kernel TLS in `giong-tls`**: `TlsAcceptor::ktls(mode)` and `TlsConnector::ktls(mode)`
  hand a connection's keys to the kernel once rustls has done the handshake, and the
  kernel encrypts and decrypts from then on; the `TlsStream` API stays the same.
  `Ktls::Off` is the default; `Ktls::Auto` uses the kernel where it can do everything
  rustls would have done (the `tls` module, every cipher suite the configuration
  allows in both directions, and new TLS 1.3 keys on a live connection, Linux 6.14+)
  and keeps the connection in the process otherwise; `Ktls::Required` fails with
  `GIONG-E2009` instead. What the kernel can do is probed once per process
  (`giong_tls::ktls_support()`, one line for a log); `TlsStream::is_ktls()`,
  `ktls_unavailable()` and `giong_tls::ktls_stats()` say which way connections went.
  Session tickets, key updates from either side, alerts, refused renegotiation and
  `close_notify` work as with rustls in the process. The TLS 1.2 AES-GCM handoff starts
  the kernel's explicit nonces past every nonce rustls used: handed rustls' IV as it is,
  the kernel would repeat the nonce of the `Finished` message under the same key. New
  error codes `GIONG-E2009` to `GIONG-E2012` explain each failure. Linux 6.0's kernel
  TLS is refused (it can crash the kernel when a connection closes); 5.15 and 6.1 on
  are tested.
- **Files over TLS without copying them**: `giong::net::TcpStream::send_file(&file,
  offset, len)` sends a range of a file with `sendfile(2)`, straight from the page cache,
  on both drivers; with kernel TLS the kernel encrypts the file as it sends it.
  `giong_tls::TlsStream::send_file` does that under kernel TLS and reads and encrypts in
  256 KiB pieces in the process otherwise. `giong-http` sends the new `Body::file(file)`
  and `Body::file_range(file, offset, len)` that way (`Transport::write_all_with_file`;
  Unix sockets read and write). A file that turns out shorter than announced is the new
  error `GIONG-E0201` (`Code::FileTooShort`), after what it had was sent. On bare metal
  (EPYC 4345P, Linux 7.0, one server core) giong-http serves a 1 MiB file over HTTPS at
  6,104 req/s with kernel TLS and `sendfile` against 4,484 with rustls (+36%; nginx with
  kernel TLS and `sendfile`: 6,039). With 64 KiB files, from memory and for small
  responses kernel TLS is 4–22% slower than rustls, so `Ktls::Off` stays the default; the
  `giong-tls` README has the table and when to turn it on. Recorded in
  `bench/results/bare-metal-epyc-4345p/linux-7.0/ktls/`.
- **`giong-tls`**: `TlsStream::write_all_vectored(bufs)` sends several buffers, a header
  and a body for example, without copying them into one first. `giong-http` uses it for
  bodies of 32 KiB or more over HTTPS, which it used to copy after the head.
- **giong**: on Linux 6.2 and newer, TCP sends of 16 KiB and more from bytes that cannot
  change (`&'static [u8]`, `Rc<[u8]>`, `Arc<[u8]>`, so `giong-http`'s static bodies) go
  out without a copy into the kernel (`IORING_OP_SEND_ZC`, `zero-copy-send`): the network
  card reads them, and the write still returns as soon as they are queued, so a writer is
  never held to the peer's acknowledgements. A vectored write may add up to 4 KiB from
  other buffers (an HTTP head), which are copied aside. Bytes that can change once the
  write returns (a `Vec`) are copied as before. A socket goes back to plain sends for good
  when the kernel reports that it copied the data anyway (loopback, a card without
  scatter-gather) or cannot send this way (kTLS); Unix sockets never use it. On bare metal
  (Linux 7.0, 25 GbE) it cuts the CPU time per request by 16% at 64 KiB, 62% at 256 KiB,
  68 to 72% at 1 MiB and 85 to 86% at 16 MiB across runs, at the same request rate.
  `bench/uring-features.sh` measures each optional io_uring feature against the rest, on
  one machine or two.
- **giong**: `DriverChoice::io_uring_features` lists the optional io_uring features a
  worker uses (`giong::IoUringFeature`), and its one-line form names them
  (`io_uring (chosen automatically), using packed-buffers`). Each is probed when a worker
  starts and skipped where the kernel lacks it. `GIONG_IO_URING_OFF` (names, or `all`)
  turns them off for tests and benchmarks, as `GIONG_RING_TIER` does for the ring setup.
- **giong**: `TcpStream::poll_recv` and `UnixStream::poll_recv`, the poll form of `recv`,
  for futures written by hand and for adapters such as giong-compat.
- **giong**: `TcpStream::send_with_control(buf, control)`, one `sendmsg` with ancillary
  data, on both drivers (giong-tls sends TLS alerts and key updates through it).
- **giong-compat**, a new crate: `Compat` gives giong's `TcpStream`, `UnixStream` and (with
  the `tls` feature) giong-tls's `TlsStream` the `AsyncRead`, `AsyncWrite` and
  `AsyncBufRead` traits of `tokio::io` and of `futures_io`, so that crates generic over
  their transport run on giong with no Tokio runtime: tested with tokio-rustls,
  futures-rustls, tokio-tungstenite, h2 (also over giong-tls with ALPN), hyper's HTTP/1
  connection API (against giong-http both ways) and tokio-util's codecs, on io_uring and
  epoll. Writes are buffered like `BufWriter` (64 KiB by default) and sent on `flush`, when
  the buffer is full or when a read waits; a partly read chunk never holds the worker's
  receive pool; `TCP_NODELAY` is turned on. It costs a copy each way (none for reads
  through `AsyncBufRead`), measured by `bench/compat.sh` in four sessions (sending 10–20%
  slower, receiving with `read` 6–13% more CPU per byte). Errors `GIONG-E1401` (an earlier
  buffered write failed), `E1402` (write after shutdown) and `E1403` (invalid setting). A
  hyper server over `Compat` needs a `hyper::rt::Timer` for its header timeout; the README
  shows one built on giong's timers.
- **Verification**: two new fuzz targets in the nightly fuzz workflow, `hpack` (header
  blocks decoded, encoded again and compared; Huffman both ways) and `h2` (whole
  connections from a client that follows the protocol mostly, every frame the server
  writes checked against RFC 9113 and the client's flow control). The same checks run
  in `cargo test` (100,000 header blocks and 3,000 connections a run).
- **Verification**: a fuzz target for the client's side of HTTP/2, `h2_client`: frames a
  server might send, fed in pieces while requests come and go, with checks that the
  client holds no more than the windows it grants and writes only well-formed frames
  within the server's windows. 3,000 such connections run in `cargo test`.
- **Verification**: `KTLS=1 scripts/kernels.sh 6.1.155 6.18.63` loads the kernel's `tls`
  module in the QEMU guest (from Ubuntu's modules package) and requires the kernel TLS
  tests to run there (`GIONG_KTLS_REQUIRED=1`); CI does this on 5.15 (epoll), 6.1,
  Ubuntu's 6.8 and 6.18, and loads the module on its runners for the `test`,
  `fallback`, `tsan` and `docker` jobs.
- **Verification**: `scripts/check.sh fallback` (and CI's `fallback` job) also runs the
  suite with the optional features off, and the QEMU kernels include 6.12, the first with
  packed buffer rings; every QEMU run checks which features giong found.
- **Benchmarks**: `bench/tls.sh` adds `giong-http-ktls` (giong-http with
  `Ktls::Required`), 64 KiB and 1 MiB responses from memory (`bytes64k`, `bytes1m`) and
  from a file (`file64k`, `file1m`, `file64k-open`), the server's CPU time per request
  and an error count; `SERVERS` and `ENDPOINTS` pick a subset. `bench/http-client.sh`
  adds a giong client with kernel TLS and the same body sizes.
- **Docs**: an addendum to the `giong-tls` security review covers kernel TLS
  (`docs/reviews/2026-11-giong-tls.md`).

### Changed

- **giong**: on Linux 5.18 and newer, a worker enters io_uring through its thread's
  registered ring table (`IORING_REGISTER_RING_FDS`) instead of the ring's descriptor, so
  the kernel no longer looks the descriptor up on each `io_uring_enter` (about 11 of the
  130 ns an enter costs). `DriverChoice` lists it as `registered-ring`.
- **giong**: on Linux 6.12 and newer, stream receives fill the worker's pool buffers piece
  by piece (a buffer ring with `IOU_PBUF_RING_INC`) instead of taking a whole 8 KiB buffer
  each, so connections that each send a little share a few buffers. With 20 workers and
  5,000 busy connections, giong-http's peak memory fell from 50 to 23 MiB (epoll: 15 MiB);
  requests per second did not change. Datagrams still take whole buffers. A stream's data
  can now be cut where a buffer fills, so one write by the peer may come back from `recv`
  in two pieces; streams never promised otherwise.
- **giong**: a stream that receives a lot at once (a bulk transfer, a large upload) is no
  longer copied out of the pool on io_uring. More than 8 receives for one stream between
  two turns of the event loop used to count as a reader falling behind: the rest was
  copied to the heap and the receive paused, which on a 256 KiB-at-a-time transfer copied
  9 bytes in 10. The limit is now an eighth of the pool (64 receives by default), and
  only data its reader left unread for a whole turn is copied, while the pool runs low or
  is empty. Receiving such a transfer on loopback now costs the worker 167 instead of
  565 ns of CPU per KiB (epoll: 169), at 3.0 instead of 1.6 GiB/s. On kernels before 6.1
  (no `DEFER_TASKRUN`), where one fast stream can fill the whole pool in a single turn,
  the cost falls by a third to a half (measured on 6.18 with the ring setups giong uses
  on 5.19 and 6.0, then on 5.15: 171 instead of 253 ns per KiB, 184 instead of 338).

### Fixed

- **giong**: Linux 6.14 to 7.2 count every io_uring ring against the locked-memory limit
  (`RLIMIT_MEMLOCK`) of a process without `CAP_IPC_LOCK`, summed over the user's processes
  (7.3 stopped, and so did 6.18 from 6.18.58): about 150 KiB per giong worker, so the
  common 8 MiB limit holds about fifty workers. Past it, a worker whose rings did not fit
  failed with a bare `Cannot allocate memory`, which stopped the runtime, and one whose
  buffer ring did not fit fell back to epoll blaming the kernel (`GIONG-E0009`, "may be a
  kernel bug"). Such a worker now runs on epoll, unless io_uring was asked for, and the
  error is the new `GIONG-E0010` (`Code::LockedMemoryLimit`), which names the limit and
  how to raise it; [DEPLOYMENT.md](docs/DEPLOYMENT.md#locked-memory-limit) has the
  settings for systemd, Docker and Kubernetes. CI's runners have 7.0 kernels and a limit,
  which a test running several runtimes at once went past; CI now lifts the limit there,
  so that the suite runs on io_uring every time, and a test sets it to nothing to check
  the fallback.
- **giong**: on Linux 6.0 and 6.1, io_uring gives up waiting on a non-blocking socket
  when a woken `sendmsg` or `recvmsg` still cannot proceed (it retries on a kernel
  thread, which then sees `O_NONBLOCK`) and completes with `EAGAIN`. giong now submits
  such an operation again instead of returning `WouldBlock`. Sockets were blocking under
  io_uring until `send_file`, which needs `O_NONBLOCK`; a test with four writers on one
  small buffer failed on both kernels without the fix.
- **giong**: a `UdpSocket` bound to port 0 could get a port that another UDP socket of the
  same user already held, in this process or another, and the two sockets then split
  each other's datagrams by a hash of the sender's address: answers went to the wrong
  socket and the one waiting for them never saw them. With `SO_REUSEADDR` or
  `SO_REUSEPORT` set, Linux picks a port for port 0 without avoiding the sockets that hold
  one with the same options; of 1,000 sockets bound to `127.0.0.1:0` at once, about 15
  pairs shared a port. `UdpSocket::bind` now sets neither option for port 0, so such a
  socket has its port to itself (binding that port again fails with `AddrInUse`);
  sockets bound to a port given explicitly share it between workers as before. This was
  the rare UDP failure in 0.4.0's CI. TCP listeners were not affected.
- **giong**, ThreadSanitizer builds only (`--cfg giong_tsan`): a socket or file closed
  with `close(2)` could still have operations queued in the ring, and a socket that got
  the same descriptor number next could have its data taken by them. Queued operations
  now go to the kernel before the close.
- **Tests**: tests that took a port from a socket closed at once, to connect where nothing
  listens or to share it between workers, now hold it with a socket that is bound but
  does not listen, so a test running alongside cannot take it in between. The
  load-balancing test judges the hand-over rule with exact load figures instead of timing
  (no worker more than two connections ahead, every run); the burst of connections is
  still run, and its spread printed, not judged.

## [0.4.0] - 2026-11-13

Foundations for services, and a look inside them. giong now runs where io_uring is
blocked or missing (Docker and Kubernetes with their default seccomp profiles, gVisor,
kernels before 6.0) on an epoll driver it falls back to by itself, about as fast as Tokio
there, and it says when and why it does. On Ubuntu 24.04's own 6.8 kernels, whose
backported bug rejects every io_uring buffer ring, it now runs on io_uring at full speed.
`giong-http` streams bodies both ways, `giong-web` gains `tracing`, and an example
REST API built only on giong's crates (PostgreSQL, Redis, HTTPS) serves 1.5 to 2.1 times
as many requests per second as the same API on axum. The new `giong-mcp` lets an AI agent
look inside a running service and names the task that blocks a worker. An idle
connection now costs 1.9 KiB instead of 10.9 (axum 20.4, Go 18.9), and new work is
balanced across workers when it is placed. Two changes in `giong-http` break code that
used it: `Body` is `#[non_exhaustive]`, and a closure passed to `Server::serve` needs its
argument's type written.

### Added

- **giong**: `giong::driver_choice()` (on a worker) and `Handle::driver_choice(worker)`
  (from any thread) say which driver a worker runs on, whether `Builder::driver`,
  `GIONG_DRIVER` or giong chose it, why io_uring is not used when giong fell back to epoll
  (the full `GIONG-E…` error), and which kernel bugs giong works around. Falling back to
  epoll by itself is also said once per process on stderr, with the reason; naming a
  driver chooses without it. `giong-mcp`'s `overview` shows the choice for each worker
  and warns when workers fell back to epoll.
- **Verification**: CI's `test`, `fallback` and `tsan` jobs fail if giong would not choose
  io_uring by itself on the runner (`GIONG_TEST_EXPECT_DRIVER=io_uring`), instead of quietly
  testing epoll only, and the whole suite also runs on Ubuntu 24.04's own kernel
  (6.8.0-147) in QEMU: `scripts/kernels.sh ubuntu-6.8.0-147` boots any kernel Ubuntu ships.
  Every QEMU run checks the driver giong chose and the kernel bugs it worked around.
- **An epoll driver**, so that giong runs where io_uring is blocked or missing: in a
  Docker container with the default seccomp profile, in Kubernetes with `RuntimeDefault`,
  under gVisor, with the `kernel.io_uring_disabled` sysctl, and on kernels older than 6.0
  (tested on 5.15). A worker falls back to it by itself when io_uring cannot be set up;
  `Builder::driver(DriverKind::IoUring | DriverKind::Epoll)` or `GIONG_DRIVER=io_uring|epoll`
  choose explicitly (asking for io_uring where it is blocked fails with `GIONG-E0001`, as
  before), and `giong::driver_kind()` tells which driver a worker got. Every API behaves
  the same on both; on epoll, file operations run on a pool of blocking threads, except on
  pipes and sockets, and a file is closed only once the threads are done with it. On one
  core, epoll does what raw Tokio and a hand-written epoll server do (158k requests per
  second on a small response at 50 connections, 2.02 system calls per request), while
  io_uring keeps its lead where batching counts: 55.7k against 32.7k requests per second
  on an 8 KB response. The README has the full comparison.
- **Verification**: `scripts/check.sh fallback` also runs the suite on epoll;
  `scripts/check.sh seccomp` runs it with io_uring blocked the way Docker blocks it
  (`scripts/no-io-uring.py`), and CI runs it inside a Docker container with the default
  profile and on a real 5.15 kernel. ThreadSanitizer runs on both drivers.

- **`giong-mcp`**, a new crate: an MCP server that lets an AI agent look inside a running
  service. Started with `GIONG_MCP=127.0.0.1:7777` (or `Config::tcp`/`Config::unix` in
  code), it listens only on loopback or a Unix socket (`GIONG-E1301` otherwise), refuses
  requests whose `Host` or `Origin` is not local, and takes an optional bearer token. Five
  read-only tools: `overview` (process, workers, warnings), `workers`, `tasks` (live tasks
  by the line that spawned them), `sources` (connection pools) and `profile` (where the
  workers spend their time over a window). It runs on a thread of its own, so it answers
  when every worker is stuck, and names the task a blocked worker is in.
- **giong**: `giong::observe`, what giong-mcp reads. `Handle::pulse(worker)` returns a
  worker's counters (event-loop turns, polls, sleeps, idle time, spawned tasks) and the
  task it is polling, from any thread, without disturbing it. `spawn`,
  `Handle::spawn_on` and `Handle::spawn_balanced` record the line that called them, and
  `observe::snapshot()` groups a worker's live tasks by it, with its timers, I/O in
  flight, receive buffers and registered `Source`s. `Handle::set_profiling` and
  `observe::take_profile()` time task polls by spawn location. The counters cost about
  nine instructions per task poll (callgrind, tasks that only yield); profiling, while
  off, one load per batch of tasks.
- **giong-postgres**, **giong-mysql**, **giong-redis**: pools register themselves as
  `giong::observe` sources (server and database, never credentials), so giong-mcp shows
  their connections, waiters and errors.

- **Streaming bodies in `giong-http`'s server**, both ways, with backpressure.
  - Request bodies read as they arrive: a handler whose `Handler::stream_body(&req)`
    returns `Some(limit)` is called once the head is in, and reads the body with
    `req.body_stream()` (`BodyStream::chunk`, `read_to_end`), one piece in flight at a
    time. Nothing is read until the handler asks, so it can refuse an upload before the
    client sends it (`100 Continue` only then). `Content-Length` and chunked bodies are
    both streamed; a body announced past the limit gets `413` without calling the
    handler, one that grows past it fails with `GIONG-E1111`; a client that closes or
    stalls (each piece gets `request_timeout`, the whole body no deadline) gives
    `GIONG-E1112`, broken chunked framing `GIONG-E1113`. A handler that answers before
    the end of the body gets its response sent, then the connection closes.
  - Response bodies written as they are produced: `Body::channel()` gives a
    `BodySender` and a `Body` for the response. The head goes out when the handler
    returns, each piece as soon as it is sent, with `Transfer-Encoding: chunked` (to an
    HTTP/1.0 client without a length, then the connection closes). `send` waits until
    the previous piece is written; it fails with `GIONG-E1114` once the client is gone
    or the response has no body (`HEAD`, 204, 304). `BodySender::abort` ends the body
    without its last chunk, so the client sees it is incomplete. Large pieces are written
    without a copy, as large bodies are.
  - The connection fuzz target streams request and response bodies too.
- **`giong-web`**: streaming and `tracing`.
  - `Router::stream_bodies(max)`: the routes of that router (wherever it is nested) read
    their body as it arrives, with `Req::body_stream()`, up to `max` bytes. `?` on a
    body error answers `413` (`GIONG-E1111`) or `400` (`GIONG-E1112`, `E1113`);
    `Req::json` on such a route is a `500` whose logged cause says to use the stream.
    `Timeout` leaves these requests alone, `Compression` leaves streamed responses
    alone, and `Logger` writes `"bytes":null` for them.
  - `middleware::Trace`, behind the new `tracing` feature: each request runs in a
    `request` span (target `giong_web`) with OpenTelemetry's field names
    (`http.request.method`, `url.path`, `http.route`, `http.response.status_code`,
    `client.address`) plus `request_id` and `worker`, so events the handler records carry
    them; the span ends with one event, at `ERROR` with the code and cause for a `5xx`.
  - 4 new error codes, `GIONG-E1111` to `E1114`; 87 in all.
- **`examples/rest-api`**, a complete REST API on giong's own crates: users in
  PostgreSQL (`giong-postgres`), read through a Redis cache (`giong-redis`), served over
  HTTPS (`giong-tls`) by `giong-web`, with create, read, update, delete, keyset pages and
  an NDJSON export streamed with `Body::channel`. Each worker has its own pools and
  listener. Its test starts a throwaway PostgreSQL and Redis and goes through every route,
  including reads with the cache down. `bench/rest-api.sh` measures it against the same
  API on axum 0.8 (`bench/rest-api-axum`), one worker each over HTTPS: 69.9k against
  47.2k requests per second on cached reads, 35.9k against 19.5k on pages from
  PostgreSQL, 54.1k against 25.8k on inserts (medians of 5 rounds; method and ranges in
  the example's README).

- **Load balancing across workers**, without moving a task once it has started (so tasks
  still need not be `Send`):
  - `Handle::spawn_balanced(f)`: `f` waits in a queue shared by the workers, and the
    first worker with nothing else to run takes it; busy workers also take one now and
    then, so no job waits for ever. 64 jobs of uneven CPU cost started from one worker
    finish in 5.7 ms on 4 workers (median of 15 rounds), against 6.9 ms placed
    round-robin and 16.8 ms on the worker that started them; the slowest round took 6.5,
    10.4 and 19.7 ms (`bench/spawn-balanced`).
  - `TcpListener::bind_balanced(addr)`: listeners of the same runtime on the same address
    form a group, and a worker that looks clearly busier than another member hands each
    new connection it accepts to that member. `SO_REUSEPORT` alone spreads connections by
    a hash of their addresses, so with 6 connections on 3 workers running a CPU-heavy
    route the result depends on where the hash puts them: over 10 runs plain listeners
    gave 37,000 to 54,000 requests per second (median 51,600, p99 448 µs), balanced ones
    47,000 to 59,000 (median 53,000, p99 408 µs) (`bench/balance.sh`).
  - `Handle::least_loaded_worker()`, from hints each worker publishes between batches of
    tasks (live tasks, runnable tasks, asleep or not), plus work sent to a worker that it
    has not taken in yet. Publishing them costs about 0.1% of the instructions per request
    of a small HTTP response.

- **`giong-web`**, a new crate: routing, middleware and JSON for HTTP services on
  giong-http.
  - A handler is an `async fn(Req<S>) -> Result<Response, Error>`, and `?` works on any
    error. `Router::new().get("/users/{id}", user).nest("/teams/{team}", members)
    .layer(m).build(state)` builds an `App` per worker, with no locks and nothing `Send`.
    Patterns have parameters (`{id}`) and a catch-all (`{*path}`); a literal segment wins
    over a parameter, a parameter over a catch-all, with backtracking. `HEAD` is answered
    by the `GET` route, `OPTIONS` and `405` with `Allow` are answered for every path,
    and a `404` for `/users/` names `/users` when that exists.
  - `req.param::<u64>("id")?` and `req.query_param::<u32>("page")?` parse into any
    `FromStr` type: a value that does not parse is a `400` (`GIONG-E1205`) naming the
    parameter and the expected type, and asking for a parameter the route lacks is a
    `500` (`GIONG-E1206`) whose cause names the route. With the `serde` feature,
    `req.json::<T>()` (`415`, `400` or `422`: `GIONG-E1208`, `E1207`), `req.query::<T>()`
    and `json(status, &value)`.
  - Every error answer is an RFC 9457 problem+json body with a stable code (`{"status":
    404,"code":"GIONG-E1203","title":"Not Found","detail":"no route for GET /x"}`), and
    the request id when there is one. `Error::bad_request(code, detail)` and its
    siblings make one with your own code; an error that is not one becomes a `500`
    (`GIONG-E1210`) whose cause is logged and never sent, or a `503` with `Retry-After`
    (`GIONG-E1211`) when it is a giong error for a database or service that cannot be
    reached. A 5xx no `Logger` reported goes to stderr. Two routes for the same requests,
    or an invalid pattern, panic at startup with a code and the line that added them.
  - Middleware is a trait with one `async fn call(&self, req, next)`; they run in the
    order added, and those of a nested router only for its routes. Included:
    `RequestId` (`X-Request-Id`, incoming ids trusted only if asked), `Logger` (one JSON
    line per request with its route, status, duration, request id and, for errors, the
    code and cause; written by a background thread, never on the worker), `Cors`
    (nothing allowed until named; a preflight that is refused says why, `GIONG-E1212`),
    `Compression` (gzip at level 1 for bodies from 1 KiB, in 64 KiB slices that yield to
    other tasks) and `Timeout` (`503`, `GIONG-E1209`). Settings that cannot work, such as
    any origin with credentials, panic with `GIONG-E1213`.
  - `App::handle(Request)` answers without a socket, so routes and middleware are tested
    with plain unit tests (`Request::from_bytes`).
  - On one core against axum 0.8 with the same serde handlers (`bench/web.sh`, median of
    5 rounds): 152.5k requests per second on `/json` against 118.3k, 28.0k on a list of
    100 users against 15.2k, 140.5k on `/users/{id}` against 107.1k; with request ids,
    gzip and a timeout, 126.2k against 65.8k on `/json` and 12.0k against 5.2k on the
    gzipped list (tower-http for axum). The router, parameters and serde cost about 5%
    against giong-http's bare handler.
  - Two fuzz targets (`giong-web/fuzz`, 17 in all): the route table against a slow
    reference matcher, and any bytes as a request to an app with every middleware, whose
    answer must be well formed (status and headers, problem+json with a code for every
    error, gzip that decodes to what the handler wrote, one JSON log line that agrees
    with the response, the request id sent back).
- **`giong-http`**: `Handler`, the trait the server calls; every `Fn(Request) -> impl
  Future<Output = Response>` is one, and a type can implement it to borrow from itself
  while it answers (giong-web's `App` does). `Response` gains `headers()`,
  `get_header`, `remove_header`, `body_bytes`, `take_body` and typed extensions
  (`with_extension`, `extension`); `Request` gains `from_bytes`, to make one in a test,
  and `with_peer_addr`. `reason_phrase(status)`.
- `giong::try_worker_id()`: the index of the worker running the caller, or `None` off
  the runtime. 13 new error codes, `GIONG-E1201` to `E1213`, for giong-web; 81 in all.

- **`giong-http`**: what the client lacked for production traffic.
  - HTTP proxies: `ClientBuilder::proxy` with `Proxy::all`, `Proxy::http` or
    `Proxy::https`, or `Proxy::from_env` for `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and
    `NO_PROXY`, read the way curl reads them and only when asked. `NO_PROXY` takes host
    names (and every name under them), addresses and ranges (`10.0.0.0/8`, `fd00::/8`),
    ports and `*`. `http` URLs go to the proxy in absolute form; `https` goes through a
    `CONNECT` tunnel, so the proxy sees only the host name. Credentials in the proxy's
    URL go to the proxy only, never through the tunnel, and never appear in `Debug`
    output or errors. Connections are pooled per route, so direct and proxied ones never
    mix. Plain `http://` proxies only: no SOCKS and no TLS to the proxy itself yet.
  - gzip and deflate bodies: responses are asked for with `Accept-Encoding: gzip,
    deflate` and decompressed as they arrive. The size limit applies to what comes out,
    so a small "zip bomb" fails at the limit instead of filling memory. The gzip checksum
    and length are checked, multi-member gzip and deflate with or without its zlib
    wrapper are read, and a body cut short is an error, never a shorter body.
    `ClientBuilder::decompress(false)` turns it off, a request that sets its own
    `Accept-Encoding` gets the bytes as sent, and `br` and `zstd` bodies arrive
    untouched. New dependency: `miniz_oxide` (pure Rust, the inflater flate2 uses), in
    the `client` feature only.
  - Streamed bodies: `RequestBuilder::send_streaming` returns a `StreamingResponse` once
    the head has arrived, and its `chunk()` gives the body piece by piece (64 KiB at
    most, decompressed), whatever its size. The request timeout covers everything up to
    the head, then each piece. A body read to its end gives its connection back to the
    pool; one dropped part way closes it. As with `send`, an HTTPS body that ends with
    the connection needs the TLS `close_notify`.
  - `ErrorKind::Proxy` (`GIONG-E1110`) for a proxy that refuses a request or a tunnel: a
    407 says how to give credentials, a 403 suggests `no_proxy`, and 502 and 504 are
    transient. A proxy that cannot be reached is `Connect` (`GIONG-E1102`), and its
    message names the proxy. 68 error codes in all.
- **Verification**: coverage-guided fuzzing of every parser that reads bytes from the
  network, with 12 new cargo-fuzz targets (15 in all): the client's response heads, URLs
  and gzip/deflate decoder in `giong-http`; the PostgreSQL messages, SCRAM exchange and
  URLs (`giong-postgres/fuzz/`); the MySQL packets, framing, rows and URLs
  (`giong-mysql/fuzz/`); RESP3 replies and URLs (`giong-redis/fuzz/`). CI fuzzes each
  target for 10 minutes every night, keeping the corpus, and for 60 s on pull requests
  that touch these crates. The randomised tests run the same checks under `cargo test`.
- **Verification**: a `servers` CI job runs the database crates against PostgreSQL 14, 15
  and 17, MySQL 8.4 and 9.1, Redis 6.2 and 7.4 and Valkey 8.0, besides the PostgreSQL 16,
  MySQL 8.0 and Redis 7.0 of the other jobs.
- **`bench/memory.sh`**: memory per connection, for 10,000 connections that are open,
  idle after a request, or waiting for their handler, and the peak under load, against
  Axum, raw Tokio and Go's `net/http` at the same thread count. `bench/hold` holds the
  connections; the README has the results.

### Changed

- **An idle keep-alive connection to `giong-http` costs 1.9 KiB instead of 10.9 KiB**, and
  one whose request is being handled 7.2 instead of 15.0 (Axum: 20.4 and 19.3, Go's
  `net/http`: 18.9 and 18.3; 10,000 connections, `bench/memory.sh`). The connection's
  task was most of it: every wrapper that took a future by value kept two copies of it
  (the task around a spawned future, `time::timeout`, `until_shutdown`, the connection
  limit, `Conn::run`), so a 2.3 KB connection future took a 9.2 KB task. And the
  handler's future lived inside the connection's, so every idle connection was as large
  as the largest future the handler can make: one that held 8 KiB across an `.await`
  made each idle connection cost 43 KiB, 430 MB for 10,000. Now the handler's future is
  on the heap only while a request is handled, in blocks the worker reuses. With 20
  workers and 5,000 busy connections the server peaks 50 MiB above its idle memory
  instead of 120 (raw Tokio: 64 MiB, Axum: 124 MiB, Go: 184 MiB; 14 MiB on epoll).
  Throughput is unchanged within noise (7 interleaved rounds of `/json` at 100 and 1,000
  connections); callgrind counts 2% more instructions per request in user space.
- **giong**: `time::timeout` returns a `time::Timeout<F>` and `until_shutdown` a
  `giong::UntilShutdown<F>`, each only as large as the future it wraps plus a timer or a
  shutdown signal, instead of an `async fn`'s future twice that size. Awaiting them is
  unchanged. A spawned task is as large as its future, no longer twice.
- **giong**: a worker lends the kernel 16 receive buffers at first, and twice as many each
  time a turn of the event loop takes most of them, instead of all 512 at once; free
  buffers are reused most recent first, on both drivers. The kernel takes the buffers of
  its ring in turn, so with all of them lent every buffer was touched sooner or later
  and the whole pool became resident, 2 to 4 MiB per worker however light the traffic:
  with 20 workers and 100 busy connections, `giong-http`'s memory rose by 40 MiB, now by
  1 MiB.
- **`giong-http`**: a connection hands its read buffer back before its responses are
  sent rather than after, so on io_uring, where a buffer stays with the kernel until the
  send completes, the connections of one turn share fewer buffers. The buffers a worker
  keeps for connections to reuse are bounded at 4 MiB, and one that grew past 16 KiB is
  freed rather than kept. Before, up to 1,024 of
  up to 256 KiB each could stay, and a large one could be handed to a small request and
  held for as long as its handler ran.
- **`giong-http`**: `Server::serve_connection` returns its future instead of being an
  `async fn`; the future no longer borrows the `Server`.
- **giong**: a runtime that cannot use io_uring now starts on epoll instead of failing with
  `GIONG-E0001` or `GIONG-E0002`; those errors are raised only when io_uring was asked
  for. An unknown `GIONG_DRIVER` value fails with `GIONG-E0004`. `docs/DEPLOYMENT.md`
  explains when each driver is used.
- **Breaking:** **`giong-http`**: `Body` is `#[non_exhaustive]` and has a new variant,
  `Body::Stream`; a `match` on it needs a `_` arm. `Body::as_bytes` and `len` are empty
  for a stream, and `is_empty` is `false` (`Body::is_stream`, `Response::is_streaming`
  tell). `Server::max_body_size` does not apply to bodies read as a stream.
- **Breaking:** **`giong-http`**: `Server::serve`, `serve_unix` and `serve_tls` take any `Handler`. A
  closure passed to them needs its argument's type written (`|req: Request| async
  move { .. }`): Rust no longer infers it.
- **`giong-http`**: the client asks for compressed responses and decodes them by default
  (see Added); a decoded response no longer has `Content-Encoding` and `Content-Length`
  among its headers. A request that sets `Proxy-Authorization` itself is refused
  (`GIONG-E1101`): the client sets it, for the proxy only.
- **`giong-http`**: the client runs 41% fewer instructions per request (18,795 to 11,115
  under callgrind, `json`). Each request's future held, unused, the future that opens a
  connection, TLS handshake included, and copied its 8 KB or so at every await; that
  future is now boxed and lives on the heap only while a connection opens. The response
  head is no longer copied out of the buffer it was read into either. On one core,
  requests per second rose by 3 to 16%, and with 64 connections the client sends 1.6 to
  2.0 times as many as reqwest (`bench/http-client.sh`, median of 5 rounds).

### Fixed

- **io_uring on Ubuntu 24.04's own kernels.** Ubuntu's 6.8 kernels from 6.8.0-135 on
  (and the AWS, Azure, GCP and Oracle 6.8 kernels and the 6.8 HWE kernel of 22.04 built
  from them) refuse every correctly formed io_uring buffer ring: a backport of "io_uring/kbuf: use mem_is_zero()" inverted
  the check on its reserved fields, so the kernel rejects zeroed ones and accepts others.
  giong 0.3 would not start there, calling the kernel too old, and with the epoll driver
  alone it would have run on epoll without saying so. It now recognises the bug with a probe that changes nothing and registers its
  ring the way that kernel accepts, so io_uring runs at full speed; on correct kernels
  nothing changes. `giong::driver_choice()` lists it under `kernel_workarounds`
  (`KernelWorkaround::BufferRingReservedCheck`). Found on Ubuntu 24.04 bare-metal
  machines (6.8.0-147); checked on 6.8.0-134 (no bug), -135, -147 and -149.
- A kernel from 6.0 on that refuses buffer rings for another reason is no longer called
  too old: the error is the new `GIONG-E0009` and names the kernel release
  (`GIONG-E0002` stays for kernels older than 6.0).
- Tests: `accept_many_connections` and `accept_backlog_is_bounded_and_no_connection_is_lost`
  failed with "too many open files" under the 1024 soft limit that shells start with;
  they raise the soft limit up to the hard one.
- `giong-http` server: more than two blank lines before a request line start the request
  timeout. A client sending `\r\n` once a minute kept a connection open for ever.
- `giong-http` client: a kept-alive connection that received anything while idle (a `408
  Request Timeout` that some servers send before closing, the rest of a body longer than
  its `Content-Length`) is no longer used. The bytes were read as the response to the next
  request.
- `giong-http` client: a `Host` header set by hand is not sent to another origin after a
  redirect, like `Authorization` and `Cookie`.
- `giong-http` client: idle connections of an origin that is not asked for again are
  closed after the idle timeout, and the origin is forgotten. Before, they stayed open,
  with their entry, for as long as the client lived.
- `giong-postgres` and `giong-mysql`: transactions no longer run on the connections a
  pool shares. `Pool::query`, `query_one`, `query_opt` and `execute` (and `insert` in
  giong-mysql) refuse `BEGIN`, `START TRANSACTION`, `COMMIT`, `ROLLBACK`, `SAVEPOINT` and
  the other transaction statements (MySQL also `XA`, `LOCK` and `UNLOCK`) before sending
  anything, with the new error codes `GIONG-E3011` and `GIONG-E3111`
  (`ErrorKind::Statement`). Before, `pool.execute("BEGIN", &[])` left a connection that
  other tasks share inside a transaction: their statements ran in it and were never
  committed, though they had been told they succeeded. A `Pool::batch_execute` that leaves
  a transaction open (or, in MySQL, autocommit off) now closes its connection, which rolls
  the transaction back, and fails with `ErrorKind::Closed`, as do the statements pipelined
  behind it.
- `giong-postgres` and `giong-mysql`: a `PooledClient` given back while a statement is
  still in flight (its future dropped by a timeout) queues a `ROLLBACK` first. If that
  statement was `BEGIN`, the connection went back to the shared pool inside a
  transaction, because the last answer still said there was none. giong-mysql closes a
  connection given back with autocommit off.
- `giong-postgres` and `giong-mysql`: `Pool::get` waiting for a connection is woken when a
  statement whose future was dropped frees it. It waited out the wait timeout and failed
  with `PoolTimeout`.
- `giong-postgres`: rows without columns (`SELECT FROM t`) are counted; `query` returned
  none.
- `giong-mysql`: a `TIME` with more days than MySQL allows no longer overflows when it is
  read as text.
- `giong-redis`: a `watch` cancelled while waiting for `WATCH`'s reply sends `UNWATCH`.
  Before, the watch stayed on the connection, and once a pool shared it, another task's
  atomic pipeline could be skipped by `EXEC` while reporting success.
- `giong-redis`: an atomic pipeline whose `EXEC` answers nil (a watched key changed,
  outside a `Watch`) is an error, "the transaction did not run", instead of a value.
- `giong-redis`: a push message larger than `Config::max_reply_size` (a client-side
  caching invalidation) is passed over. Before, it was counted as the reply to the oldest
  command, and every later reply went to the wrong command. An attribute count out of
  range at the front of such a message (`|9223372036854775807`, or a negative one) is
  no longer multiplied: it overflowed, a panic in a debug build. Found by the `replies`
  fuzz target.
- `giong-redis`: a task waiting in `Pool::take` is woken when a shared command whose
  future was dropped frees the connection. Before, it slept until the wait timeout and
  could fail with `PoolTimeout` while the connection was free.

### Security

- `giong`: `localhost` and names under `.localhost` resolve to the loopback addresses
  without asking DNS (RFC 6761). Before, they went through the search list first, so a
  wildcard record in a search domain, or a forged answer, could point `localhost` at
  another machine, which `giong-postgres` and `giong-mysql` then trusted as local: no TLS,
  the password sent in the clear, MySQL's RSA key fetched unverified. A hosts file entry
  for such a name is used only if it is a loopback address.
- `giong-http`: chunk extensions are limited to 16 KiB per body, on the server and in the
  client. They counted toward no limit, so a peer could send about 4,000 bytes per byte of
  body, all of it held in memory until the body ended (the flaw of Node.js
  CVE-2024-22019). Such a request is answered with 400; such a response is an error.

## [0.3.0] - 2026-11-13

"Prove it": the runtime is checked in ways it was not before, and a service gets the
clients it needs. The cross-thread wake-up is model-checked with loom (which found a lost
wake-up, now fixed), the suite runs on real Linux 6.0 and 6.1 kernels (which found a start
failure on 6.0, now fixed), the HTTP parser is fuzzed every night, a two-hour soak test
looks for leaks, and `giong-tls` had a security review. The first multi-core benchmark
runs from 1 to 10 workers. Three new crates join the workspace, `giong-postgres`,
`giong-mysql` and `giong-redis`, and `giong-http` gains a client. The runtime adds
asynchronous DNS, the client side of TLS, more channels, and error codes that say how to
fix what went wrong.

### Added

- **Error codes.** Every error that giong, giong-http's client, giong-tls, giong-postgres,
  giong-mysql and giong-redis raise starts with a stable code (`GIONG-E0102: no address
  found for db.internal. Fix: …`), says what went wrong and how to fix it, and ends with a
  link to the code's page in [docs/errors](docs/errors/README.md): 65 codes. Functions still return `io::Error`;
  `giong::error::code(&err)` finds the `giong::error::Code` in it, down the chain of
  sources, so programs can match on the code instead of the message. Errors passed on from
  the kernel (connection refused, …) are unchanged and have no code.

- **Verification**: the wake-up handshakes between workers and other threads
  live in `src/notify.rs` and are model-checked with
  [loom](https://github.com/tokio-rs/loom) (`scripts/check.sh loom`, and a new
  CI job). `tests/wake.rs` runs the lost-wake-up race on real hardware.
- **Verification**: coverage-guided fuzzing of `giong-http` with cargo-fuzz: the
  request-head parser, the chunked decoder, and a whole connection served over an
  in-memory transport, in pieces of random size (`giong-http/fuzz/`). CI fuzzes each
  target for 10 minutes every night, keeping the corpus, and briefly on pull requests.
- **Verification**: a soak test (`tests/soak.rs`, `scripts/check.sh soak`): every
  worker serves TCP echo to clients on all workers that close cleanly, abort, half-close
  or cancel receives, alongside UDP, file and cross-worker traffic; afterwards no
  descriptor, memory or driver state may be left over. It runs for two hours every
  night in CI. A one-minute run makes about 1.3 million connections on four workers.
- **Verification**: the whole suite on real Linux 6.0.19 and 6.1.155 kernels, each
  booted in QEMU from an initramfs (`scripts/kernels.sh`), in CI on every change.
- **Benchmarks**: `bench/workers.sh` measures throughput from one worker to N, with CPU
  time per request and how busy the server and the load generator were, on one machine
  or with the load generator on another (`LOAD_HOST`; the Rust servers take
  `BENCH_HOST`).
- **Benchmarks**: the first multi-core results, from 1 to 10 workers on a 14-core
  i5-13500 under WSL2 over loopback, for giong, giong-http, Monoio, raw Tokio and
  Glommio (README, `bench/results/workers-i5-13500-wsl/`). giong had the highest median
  at 1, 2 and 8 workers, was level with Monoio at 4 and behind it at 6, and peaked at
  1.50M requests/s with the load generator as the limit. Scaling efficiency is not
  readable on this setup.
- **`giong-http`**
  - An HTTP/1.1 client, `giong_http::client`, behind the new `client` feature: `Client`
    (one per worker, clones share it) with `get`, `post`, `put`, `patch`, `delete`,
    `head` and `request`, and a `RequestBuilder` for headers, a body, `json` and a
    per-request timeout. A pool of kept-alive connections for each origin, at most 16 by
    default, handed out first come, first served; an idle connection the server closed
    is not used, and an idempotent request that meets a connection closing under it is
    sent once more. HTTPS through giong-tls, verified against the machine's authorities.
    Redirects followed (up to 10; never from HTTPS to HTTP; credentials kept to their
    origin). Every request has a timeout (30 s) and every response a size limit (16 MiB).
    Strict reading: an ambiguous response is an error, and its connection is not used
    again. Errors have the codes GIONG-E1101 to E1109 and say whether a retry can help
    (`Error::is_transient`). On one core, with 64 connections, it sends 1.6 to 1.8 times
    as many requests per second as reqwest, with a lower p99 (`bench/http-client.sh`).
  - A response body of 32 KiB or more is no longer copied after its head: the two go
    out in one vectored write over TCP and Unix sockets. On one worker, a 64 KiB static
    body is served 40% faster and a 1 MiB one 78% faster (an owned 1 MiB body: 2.2
    times as fast); smaller bodies are copied as before, which measured faster for
    owned bodies of 16 KiB. `Transport::write_all_with_body` sends a head and a body;
    its default copies as before, so existing transports keep compiling.
  - `Request::peer_addr`: the client's address, for logging, rate limits and
    access rules. `None` over a Unix socket. Transports report it through the
    new `Transport::peer_addr`, which has a default, so existing transports
    keep compiling.
  - `Server::max_connections`: the most connections one `serve` call (normally
    one per worker) keeps open. At the limit the server stops accepting, and new
    clients wait in the kernel's listen queue instead of being refused.
- [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md): how to allow io_uring in Docker, Docker
  Compose and Kubernetes without turning seccomp off.
- **Sync**
  - `sync::oneshot`: a channel for one value, to hand a result back to the task that
    asked for it, from any worker or thread. `Sender::closed` tells the producer that
    nobody is waiting any more.
  - `sync::mpsc::bounded`: a multi-producer channel that holds at most `n` values.
    `send` waits while it is full, so a fast producer slows down to the consumer's pace;
    waiting senders get room in arrival order, and a cancelled `send` passes its place on.
- **Networking**
  - Vectored writes: `TcpStream::write_vectored` and `write_all_vectored` (and the same
    on `UnixStream`) send several buffers one after the other with one `sendmsg`, up to
    1,024 per call, instead of copying them into one. `IoBuf` is implemented for
    `Cow<'static, [u8]>`, so static and owned pieces can go in the same call.
  - Name resolution that does not block the worker: `net::lookup_host` and
    `net::Resolver`. Reads `/etc/hosts`, then asks the servers in `/etc/resolv.conf`
    with `A` and `AAAA` queries in parallel over UDP, again over TCP when an answer is
    truncated, follows CNAMEs, applies the search list and `ndots` (so Kubernetes
    service names work), fails over to the next server, and caches answers for their
    TTL (at most 5 minutes). Reloads the files when they change.
  - `TcpStream::connect` with several addresses tries them the Happy Eyeballs way
    (RFC 8305): families alternate and each attempt gets 250 ms before the next starts
    alongside it, so an address that never answers no longer costs a TCP timeout.
- **Files**
  - `fs::read_dir` lists a directory: `ReadDir::next_entry` returns `DirEntry`s with
    the name, path, inode number and type (from the directory itself, so no `stat` per
    entry on most filesystems), and `metadata()`. io_uring cannot read directories, so
    each batch of about a hundred entries is a direct `getdents64` call on the worker,
    which yields to other tasks between batches.
  - `File::allocate` (`fallocate`) reserves disk space for a range, growing the file if
    needed, so writes there cannot fail for lack of space.
  - `Metadata::file_type` and `fs::FileType`.
- **`giong-tls`**
  - The client side: `TlsConnector::connect(server_name, tcp)` checks the server's
    certificate against trusted authorities and the name (a DNS name sent through
    SNI, or an IP address). Trust the machine's certificate authorities
    (`with_system_roots`, which honours `SSL_CERT_FILE` and `SSL_CERT_DIR` and knows
    where the common distributions keep their bundle), Mozilla's compiled in
    (`with_webpki_roots`, behind the new `webpki-roots` feature), or your own
    (`with_root_pem`, `with_roots`). `alpn` offers protocols, `client_auth` presents a
    client certificate for mutual TLS, and clones share a session cache so that
    reconnecting resumes the session.
  - `TlsStream::peer_certificates` and `TlsStream::resumed`.
  - `TlsStream::received_close_notify`: whether the peer ended the connection with a
    TLS `close_notify` alert, or the TCP connection merely closed, which anyone on the
    path can cause. Check it before trusting data that ends where the connection ends.
- **`giong-postgres`**, a new crate: a PostgreSQL client and connection pool for giong,
  speaking the wire protocol itself (no libpq, nothing from Tokio).
  - `Client` with `query`, `query_one`, `query_opt`, `execute`, `batch_execute`,
    `transaction` and `cancel_token`. Tasks sharing a connection pipeline their
    statements; every statement is prepared once per connection and kept in a bounded
    cache, and prepared again by itself after a schema change.
  - `Pool`, one per worker: statements that stand alone share the least busy
    connection, `get()` takes one for a transaction and rolls back what is left open
    when it comes back, and new statements avoid a connection stuck behind a slow one.
  - TLS through `giong-tls`, on by default for remote hosts and always verified;
    SCRAM-SHA-256, MD5, and clear-text passwords only over TLS or to this machine.
  - `Config::from_url`, strict about unknown parameters and about `sslmode` values
    that would silently fall back to no encryption.
  - Errors with an `ErrorKind` (each has its giong code, `GIONG-E3001` to `GIONG-E3010`,
    shown in front of the message), the server's SQLSTATE code and every field it sent;
    finite defaults for the connect timeout (10 s), the statement timeout (30 s,
    enforced by the server), the result size (64 MiB), the statement cache (256) and
    the pool wait (5 s).
- **`giong-mysql`**, a new crate: a MySQL 8 client and connection pool for giong, speaking
  the client/server protocol itself (no libmysqlclient, nothing from Tokio), with the same
  shape as giong-postgres.
  - `Client` with `query`, `query_one`, `query_opt`, `execute`, `insert` (returns the
    `AUTO_INCREMENT` id), `batch_execute`, `transaction` and `cancel_token` (`KILL QUERY`).
    Tasks sharing a connection pipeline their statements; every statement is prepared once
    per connection, kept in a bounded cache, and run with the binary protocol. Messages
    over 16 MiB are split and joined both ways.
  - Transactions that cannot end silently: after the server rolls one back (deadlock) or
    commits it (DDL), its later statements and `commit` fail instead of running outside
    it.
  - `Pool`, one per worker, as in giong-postgres.
  - TLS through `giong-tls`, on by default for remote hosts and always verified.
    `caching_sha2_password` (fast path; the password itself only over TLS or a Unix
    socket, or RSA-encrypted with a configured key or, on loopback, the server's) and
    `mysql_native_password`; `sha256_password` and clear text only over TLS.
  - `Config::from_url`, strict about unknown parameters and refusing
    `ssl-mode=PREFERRED`. Sessions run in UTC; session variables can be set when
    connecting.
  - Errors with an `ErrorKind` (`GIONG-E3101` to `GIONG-E3110`), MySQL's error number and
    SQLSTATE; finite defaults for the connect timeout (10 s), the `SELECT` timeout (30 s,
    enforced by the server), the result size (64 MiB), the statement cache (256) and the
    pool wait (5 s).
  - `bench/mysql.sh` compares it with mysql_async and SQLx.
- **`giong-redis`**, a new crate: a Redis client and connection pool for giong, speaking
  RESP3 itself (Redis 6 and later, Valkey; nothing from Tokio).
  - `Client` with `query` for any command (built with `cmd`), read as the Rust type asked
    for (`FromValue`: `Option<String>`, `i64`, `Vec<(String, f64)>`, `HashMap`, tuples,
    `Value`...), and methods for the everyday commands (`get`, `set`, `set_ex`, `set_nx`,
    `del`, `exists`, `expire`, `incr`, `mget`, `hget`, `hset`, `hgetall`, `publish`,
    `ping`). Tasks sharing a connection pipeline their commands.
  - `Pipeline`, made atomic (`MULTI`/`EXEC`) with `atomic()`; `Client::watch` for
    optimistic transactions; `query_blocking` for `BLPOP`, `XREAD ... BLOCK` and the
    other blocking commands. Commands that would change the connection for the other
    tasks sharing it (`MULTI`, `SELECT`, `SUBSCRIBE`, `AUTH`...), and blocking commands
    sent with `query`, are refused before they are sent, with what to use instead.
  - `PubSub`, on a connection of its own, with patterns; waiting for a message can be
    cancelled without losing one.
  - `Pool`, one per worker: commands share the least busy connection, steering away from
    one stuck behind a slow command; `take()` gives a task a connection to itself, and a
    connection left in a blocking command is closed rather than returned.
  - ACL users, TLS through `giong-tls` (`rediss://`, always verified), Unix sockets, and
    `Config::from_url`, strict about unknown parameters.
  - Errors with an `ErrorKind` (`GIONG-E3201` to `GIONG-E3211`) and the server's error
    code (`WRONGTYPE`, `NOSCRIPT`...); finite defaults for the connect timeout (10 s), the
    response timeout (30 s; a late reply is dropped and the connection stays usable), the
    reply size (64 MiB; a larger reply is thrown away as it arrives) and the pool wait
    (5 s).
  - `bench/redis.sh` compares it with redis-rs and fred.

### Changed

- The messages of errors giong raises itself now start with their code and end with a
  link (see Added). Their `io::ErrorKind`s are unchanged. `time::Elapsed` turned into an
  `io::Error` now carries `GIONG-E0007` instead of being a bare `TimedOut`.
- When io_uring is blocked or missing (Docker's default seccomp profile, gVisor, the
  `kernel.io_uring_disabled` sysctl), starting a runtime now fails with an error that says
  so and links to the new [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md), instead of a bare
  "Operation not permitted".
- **Breaking:** `Handle::spawn_on` returns a `RemoteJoinHandle` to the task's result
  instead of a `bool`. The handle is `Send` and `Sync`: await it on any worker or on a
  plain thread, `abort()` it from anywhere (the future is dropped on its own worker), or
  drop it to detach the task as before. A job a stopped worker refuses resolves to
  `JoinError::Cancelled`, where `spawn_on` used to return `false`; a panic in the closure
  or the task resolves to `JoinError::Panic`. The output must be `Send`. A worker index
  out of range now panics with `GIONG-E0008` instead of returning `false`.
- **Breaking:** `TcpStream::connect` takes the new `net::ToSocketAddrs` instead of
  `std::net::ToSocketAddrs`, and resolves host names without blocking. Socket addresses,
  `(ip, port)`, `"host:port"`, `(host, port)` and slices of addresses work as before;
  custom implementations of the standard trait no longer do. `bind` is unchanged.

### Fixed

- A wake-up from another thread could be lost, leaving the task asleep until
  something else woke it. The executor cleared a task's "queued" flag with a
  plain store before polling it; a waker that published new state and then saw
  the flag still set skipped the enqueue, while the poll could read the state
  from before the wake-up. It needs state that is shared without a lock (a
  `Mutex` hides it), and on x86 it hit about 70 in a million such wake-ups. The
  flag is now cleared with a swap, which synchronises with the waker.
- On Linux 6.0 a runtime could fail to start with "giong needs io_uring buffer rings
  (Linux >= 6.0): Bad address", depending on what happened to be mapped next to the
  receive buffer ring: 6.0 pins one page more than the ring needs (fixed in 6.1). The
  ring now has a spare page. Found by running the tests on a real 6.0 kernel.

### Security

- A [security review of giong-tls](docs/reviews/2026-11-giong-tls.md) and of every crate
  that uses it found two issues in code that is new in this release, both fixed before it
  shipped:
  - The `giong-http` client accepted an HTTPS response body that ends where the
    connection ends (no `Content-Length`, not chunked) when the TCP connection closed
    without a TLS `close_notify`, so someone on the path could cut it short. Such a
    response is now an error (`GIONG-E1106`).
  - `giong-mysql` kept part of a packet received after the plaintext greeting and read it
    after the TLS handshake as if it had come through TLS, so someone on the path could
    slip bytes into the encrypted session (the flaw of CVE-2021-23222 in PostgreSQL
    clients). Any byte left over before the handshake now ends the connection.

### Known limitations

- Not run in production yet.
- The multi-core benchmark ran under WSL2 over loopback; scaling on bare metal and a
  physical network are not measured.
- The `giong-tls` review was done by the project's AI agent; an independent review is
  still wanted.
- No HTTP/2, no streaming HTTP bodies, and tasks do not move between workers.

## [0.2.1] - 2026-11-12

A patch release: a file descriptor leak at shutdown, and the logo on crates.io.

### Fixed

- Drain pending file and socket closes before cancelling I/O at runtime shutdown
  to prevent file descriptor leaks
  ([#4](https://github.com/giong-run/Giong/issues/4), thanks to
  [@alejandrodev-vn](https://github.com/alejandrodev-vn)).
- The README logo now uses absolute URLs, so its dark-mode variant also loads on
  crates.io (relative paths only resolve on GitHub).

## [0.2.0] - 2026-11-12

giong becomes a workspace of three crates: the runtime, an HTTP/1.1 server library and
TLS. The runtime gains graceful draining, Unix sockets, multishot UDP and the rest of the
file operations, and is now checked under ThreadSanitizer and on the io_uring setups of
older kernels.

### Added

- **`giong-http`** (new crate): a small, strict HTTP/1.1 server. One async handler; bodies
  by `Content-Length` or chunked; keep-alive and pipelining; limits on head and body size;
  timeouts for idle connections, slow requests and slow readers; graceful shutdown.
  Requests a proxy in front could read differently (two `Content-Length` headers,
  `Content-Length` with `Transfer-Encoding`, bare LF, folded headers) are refused with
  `400`. `Server::serve` for TCP, `Server::serve_unix` for Unix sockets, `Server::serve_tls`
  for HTTPS behind the `tls` feature, and the `Transport` trait with
  `Server::serve_connection` for anything else.
- **`giong-tls`** (new crate): server-side TLS 1.2 and 1.3 on rustls with `ring`.
  `TlsAcceptor` and `TlsStream`; receiving is cancel safe, and a cancelled write poisons
  the sending side of the connection instead of corrupting the record stream.
- **Runtime**
  - `Builder::shutdown_grace`: after a worker's main future returns, its remaining tasks
    get this long to finish the request they are working on. `is_shutting_down()` tells a
    task that it is time to stop taking new work.
  - `GIONG_RING_TIER=coop|basic` forces the io_uring setup used on kernels older than 6.1,
    so those paths can be tested on a new kernel.
- **Networking**
  - `UnixListener` and `UnixStream`, with the same interface as their TCP counterparts,
    plus `UnixStream::pair`.
  - `UdpSocket::recv_from` and `recv` on multishot `recvmsg` with the provided buffer
    ring: cancel safe, one submission for the life of the socket, datagrams returned as a
    `Datagram` borrowed from the worker's pool (`Datagram::is_truncated` reports one that
    was longer than a pool buffer). `UdpSocket::set_broadcast`.
- **Files**
  - `File::metadata`, `fs::metadata` and `fs::symlink_metadata` (`statx`), with `Metadata`
    (`len`, `is_file`, `is_dir`, `is_symlink`, `mode`, `modified`).
  - `fs::read`, `fs::write`, `fs::rename`, `fs::remove_file`, `fs::remove_dir`,
    `fs::create_dir`, and `OpenOptions::custom_flags`.
- **Verification**
  - `scripts/check.sh`: the whole suite repeated in release mode, on all three io_uring
    setup tiers, and under ThreadSanitizer. CI runs all of it, plus a build with Rust 1.80.
  - Sanitizer builds (`--cfg giong_tsan`) close descriptors with `close(2)` instead of
    through the ring, which ThreadSanitizer cannot see and reported as races on reused
    descriptor numbers.
  - 169 tests across the three crates (87 in 0.1).
- **Benchmarks**: `giong-http` in `bench/run.sh`; a two-core run; `bench/tls.sh` (HTTPS
  against Axum + rustls) and `bench/fs.sh` (file I/O against Tokio and blocking `std`).
  Every benchmark server now starts one worker per CPU it is allowed to run on.
- **Documentation**: logo and brand assets in `assets/`; the README shows the logo for
  light and dark themes, and the API documentation uses the giong icon.

### Changed

- **Breaking:** `UdpSocket::recv_from(buf)` and `recv(buf)`, which read into a buffer of
  the caller's, are now called `read_from(buf)` and `read(buf)`, matching
  `TcpStream::read`. The names `recv_from()` and `recv()` now belong to the multishot,
  pool-buffer variants, matching `TcpStream::recv`. The two kinds must not be mixed on one
  socket: after `recv_from`, `read_from` fails with `InvalidInput`.
- The benchmark's `giong` entry is `bench/giong`, the same program as the Monoio, Tokio and
  epoll servers; `examples/http.rs` is no longer measured. All recorded results were
  measured again on a 4-vCPU machine.

### Known limitations

- A one-off read that is dropped (`TcpStream::read`, `UdpSocket::read_from`,
  `File::read_at` on a pipe or device) can still take data. Use `recv` and `recv_from`
  where a read has to be cancel safe.
- No real 6.0 kernel was available: the fallback setups are exercised by forcing them on
  6.18.
- `giong-tls` has no client side and has not had an independent security audit; the
  cryptography and the protocol are rustls's.
- Still no asynchronous DNS, no HTTP/2 and no streaming HTTP bodies.

## [0.1.0] - 2026-11-11

First release: a thread-per-core async runtime for Linux on io_uring, with TCP, UDP, files,
timers and cross-thread messaging. Not production-tested; see the limitations in the README.

### Added

- **Runtime**
  - `block_on` for a single-threaded runtime; `Builder` / `Runtime::run` for one worker
    thread per CPU, each pinned to its core with its own io_uring, run queue, timers and
    receive buffer pool.
  - `Handle` (`shutdown`, `is_shutdown`, `spawn_on`, `workers`), `handle()`, `worker_id()`.
  - Graceful shutdown: `shutdown_signal()`, `until_shutdown(fut)`, and
    `Builder::shutdown_on_signals` for SIGINT / SIGTERM.
  - A panic in a worker's main future stops the runtime and is propagated to the caller.
  - `Builder::spin_before_park`: an opt-in busy-poll mode that trades CPU for latency. A
    worker watches its ring for a while before sleeping, so it reacts to a request without
    a wake-up from the kernel.
- **Tasks**
  - `spawn` for `!Send` futures, `JoinHandle` (await, `abort`, `is_finished`), `JoinError`,
    `yield_now`.
  - A panic inside a task is caught and reported through its `JoinHandle`.
- **Networking**
  - `TcpListener` (`bind` with `SO_REUSEPORT`, `accept`, `from_std`) on multishot accept.
  - `TcpStream` (`connect`, `recv`, `read`, `write`, `write_all`, `shutdown`,
    `set_nodelay`, `peer_addr`, `local_addr`, `from_std`).
  - `recv` uses multishot receive with a kernel-provided buffer ring and returns a
    `RecvBuf` borrowed from the worker's pool.
  - `UdpSocket` (`bind`, `connect`, `send`, `recv`, `send_to`, `recv_from`, `from_std`),
    IPv4 and IPv6.
  - Ownership-passing buffer traits `IoBuf` / `IoBufMut`, implemented for `Vec<u8>`,
    `String`, `Box<[u8]>`, `Rc<[u8]>`, `Arc<[u8]>`, `&'static [u8]` and `&'static str`.
- **Files**
  - `fs::File` and `fs::OpenOptions`: open, positional `read_at` / `write_at` /
    `write_all_at`, `sync_all`, `sync_data`, `close`. Every operation goes through the
    ring; there is no blocking thread pool.
- **Time**
  - `sleep`, `sleep_until`, `timeout`, backed by a six-level hierarchical timing wheel
    with 1 ms resolution. Timers never fire early.
- **Sync**
  - `sync::mpsc` unbounded channel, usable across workers and from threads outside the
    runtime.
- **Safety and backpressure**
  - Cancellation safety: when an in-flight operation's future is dropped, its buffer is
    kept alive by the driver until the kernel confirms the cancellation.
  - `recv` and `accept` are cancel safe: wrapping them in `timeout` loses no data and no
    connection.
  - A slow or stalled reader cannot starve other connections: its multishot receive is
    paused and its backlog is moved off the shared pool.
  - A multishot accept pauses once 1024 accepted connections are waiting.
  - On shutdown every operation is cancelled and awaited before memory is released.
- **Examples**: `echo`, `http` (HTTP/1.1 with keep-alive, pipelining, idle and write
  timeouts, size limits), `udp_echo` and `cat`.
- **Benchmarks**: `bench/run.sh` (throughput), `bench/scale.sh` (one connection to
  thousands, with CPU time per request) and `bench/syscalls.sh`, with seven reference
  servers (Node.js, Bun, Axum, raw Tokio, hand-written epoll, Monoio, Glommio) and the
  recorded results.
- **Tests**: 62 tests covering the executor, timers, TCP, cancellation, buffer exhaustion
  and multi-worker behaviour; `scripts/valgrind.sh` for a memcheck pass.

### Known limitations

- No Unix sockets and no asynchronous DNS (`bind` and `connect` resolve names blocking).
- No TLS and no HTTP/2.
- Not compatible with crates that require the Tokio runtime.
- Tasks never migrate between workers.
- Shutdown drops remaining connections; it does not wait for requests in progress.
- Not yet measured on more than one core or on a physical network.
- The declared minimum Rust version (1.80) and the fallback paths for kernel 6.0 have not
  been exercised yet.

[Unreleased]: https://github.com/giong-run/Giong/compare/v1.6.46...HEAD
[1.6.46]: https://github.com/giong-run/Giong/compare/v1.6.45...v1.6.46
[1.6.45]: https://github.com/giong-run/Giong/compare/v1.6.44...v1.6.45
[1.6.44]: https://github.com/giong-run/Giong/compare/v1.6.43...v1.6.44
[1.6.43]: https://github.com/giong-run/Giong/compare/v1.6.42...v1.6.43
[1.6.42]: https://github.com/giong-run/Giong/compare/v1.6.41...v1.6.42
[1.6.41]: https://github.com/giong-run/Giong/compare/v1.6.40...v1.6.41
[1.6.40]: https://github.com/giong-run/Giong/compare/v1.6.39...v1.6.40
[1.6.39]: https://github.com/giong-run/Giong/compare/v1.6.38...v1.6.39
[1.6.38]: https://github.com/giong-run/Giong/compare/v1.6.37...v1.6.38
[1.6.37]: https://github.com/giong-run/Giong/compare/v1.6.36...v1.6.37
[1.6.36]: https://github.com/giong-run/Giong/compare/v1.6.35...v1.6.36
[1.6.35]: https://github.com/giong-run/Giong/compare/v1.6.34...v1.6.35
[1.6.34]: https://github.com/giong-run/Giong/compare/v1.6.33...v1.6.34
[1.6.33]: https://github.com/giong-run/Giong/compare/v1.6.32...v1.6.33
[1.6.32]: https://github.com/giong-run/Giong/compare/v1.6.31...v1.6.32
[1.6.31]: https://github.com/giong-run/Giong/compare/v1.6.30...v1.6.31
[1.6.30]: https://github.com/giong-run/Giong/compare/v1.6.29...v1.6.30
[1.6.29]: https://github.com/giong-run/Giong/compare/v1.6.28...v1.6.29
[1.6.28]: https://github.com/giong-run/Giong/compare/v1.6.27...v1.6.28
[1.6.27]: https://github.com/giong-run/Giong/compare/v1.6.26...v1.6.27
[1.6.26]: https://github.com/giong-run/Giong/compare/v1.6.25...v1.6.26
[1.6.25]: https://github.com/giong-run/Giong/compare/v1.6.24...v1.6.25
[1.6.24]: https://github.com/giong-run/Giong/compare/v1.6.23...v1.6.24
[1.6.23]: https://github.com/giong-run/Giong/compare/v1.6.22...v1.6.23
[1.6.22]: https://github.com/giong-run/Giong/compare/v1.6.21...v1.6.22
[1.6.21]: https://github.com/giong-run/Giong/compare/v1.6.20...v1.6.21
[1.6.20]: https://github.com/giong-run/Giong/compare/v1.6.19...v1.6.20
[1.6.19]: https://github.com/giong-run/Giong/compare/v1.6.18...v1.6.19
[1.6.18]: https://github.com/giong-run/Giong/compare/v1.6.17...v1.6.18
[1.6.17]: https://github.com/giong-run/Giong/compare/v1.6.16...v1.6.17
[1.6.16]: https://github.com/giong-run/Giong/compare/v1.6.15...v1.6.16
[1.6.15]: https://github.com/giong-run/Giong/compare/v1.6.14...v1.6.15
[1.6.14]: https://github.com/giong-run/Giong/compare/v1.6.13...v1.6.14
[1.6.13]: https://github.com/giong-run/Giong/compare/v1.6.12...v1.6.13
[1.6.12]: https://github.com/giong-run/Giong/compare/v1.6.11...v1.6.12
[1.6.11]: https://github.com/giong-run/Giong/compare/v1.6.10...v1.6.11
[1.6.10]: https://github.com/giong-run/Giong/compare/v1.6.9...v1.6.10
[1.6.9]: https://github.com/giong-run/Giong/compare/v1.6.8...v1.6.9
[1.6.8]: https://github.com/giong-run/Giong/compare/v1.6.7...v1.6.8
[1.6.7]: https://github.com/giong-run/Giong/compare/v1.6.6...v1.6.7
[1.6.6]: https://github.com/giong-run/Giong/compare/v1.6.5...v1.6.6
[1.6.5]: https://github.com/giong-run/Giong/compare/v1.6.4...v1.6.5
[1.6.4]: https://github.com/giong-run/Giong/compare/v1.6.3...v1.6.4
[1.6.3]: https://github.com/giong-run/Giong/compare/v1.6.2...v1.6.3
[1.6.2]: https://github.com/giong-run/Giong/compare/v1.6.1...v1.6.2
[1.6.1]: https://github.com/giong-run/Giong/compare/v1.6.0...v1.6.1
[1.6.0]: https://github.com/giong-run/Giong/compare/v1.5.7...v1.6.0
[1.5.7]: https://github.com/giong-run/Giong/compare/v1.5.6...v1.5.7
[1.5.6]: https://github.com/giong-run/Giong/compare/v1.5.5...v1.5.6
[1.5.5]: https://github.com/giong-run/Giong/compare/v1.5.4...v1.5.5
[1.5.4]: https://github.com/giong-run/Giong/compare/v1.5.3...v1.5.4
[1.5.3]: https://github.com/giong-run/Giong/compare/v1.5.2...v1.5.3
[1.5.2]: https://github.com/giong-run/Giong/compare/v1.5.1...v1.5.2
[1.5.1]: https://github.com/giong-run/Giong/compare/v1.5.0...v1.5.1
[1.5.0]: https://github.com/giong-run/Giong/compare/v1.4.2...v1.5.0
[1.4.2]: https://github.com/giong-run/Giong/compare/v1.4.1...v1.4.2
[1.4.1]: https://github.com/giong-run/Giong/compare/v1.4.0...v1.4.1
[1.4.0]: https://github.com/giong-run/Giong/compare/v1.3.0...v1.4.0
[1.3.0]: https://github.com/giong-run/Giong/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/giong-run/Giong/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/giong-run/Giong/compare/v1.0.1...v1.1.0
[1.0.1]: https://github.com/giong-run/Giong/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/giong-run/Giong/compare/v1.0.0-rc.1...v1.0.0
[1.0.0-rc.1]: https://github.com/giong-run/Giong/compare/v0.8.0...v1.0.0-rc.1
[0.8.0]: https://github.com/giong-run/Giong/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/giong-run/Giong/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/giong-run/Giong/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/giong-run/Giong/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/giong-run/Giong/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/giong-run/Giong/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/giong-run/Giong/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/giong-run/Giong/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/giong-run/Giong/releases/tag/v0.1.0
