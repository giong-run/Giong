### Security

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

### Added

- **docs**: [how to limit what a piece of work may do](docs/guides/grants.md): plug-ins, a grant for
  each request, durable workflows, finding the rules, and what to avoid.

### Changed

- **giong** (`unstable-grants`): code outside a grant that awaits a task under it gets the
  message of its panic, not a payload of another type. Under a grant, a `..` in the path of
  `Builder::record` and of a file that a companion crate opens is taken by the path's text, as in
  `giong::fs`.
- **giong** (`unstable-grants`): under a grant, removing or renaming the granted directory
  itself is refused (it changes the directory it is in), and so is `fs::metadata` of a symbolic
  link; Unix sockets with an abstract address are refused.

### Fixed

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
