# Capability grants for task scopes

Status: design and prototype, 1.6.x, behind the `unstable-grants` feature (compiled out by
default). Error codes `GIONG-E0053` (`GrantDenied`) and `GIONG-E0054` (`SecretDenied`), from
the sandbox range.

## The problem

A service increasingly runs code it does not fully trust on its own workers: tools an AI agent
calls with arguments a model chose, plug-ins, per-tenant scripts, a dependency deep in a
request handler. The agent-security research of 2025-2026 (CaMeL, Progent, PACE, CaMeLoT)
limits what such code may do with policies checked **in the tool-call wrapper**: before the
agent calls `fetch(url)`, a policy decides whether `url` is allowed. PACE states the hole
itself: an effect the wrapper does not see (a tool, or a library inside it, that opens its own
connection) is outside the guarantee.

giong owns the layer underneath: it resolves the names, opens the sockets and files, starts the
child processes, and runs the HTTP, TLS, PostgreSQL, MySQL, Redis and QUIC clients. A check
there sees every effect a task makes through giong, whichever wrapper, tool or library asked for
it, and sees it with the information a kernel filter lacks: the host name being connected to,
not only an IP address.

A **grant** is the set of effects a piece of work may have. It rides on a
[`task::Scope`](../../src/task/scope.rs): everything the scope runs, every task those spawn and
every task group inside it can only do what the grant allows. A scope inside a granted scope
can only narrow it.

```rust
use giong::grant::{Grant, Secret};
use giong::task::Scope;

let key = Secret::new("WEATHER_KEY", std::env::var("WEATHER_KEY")?.into_bytes());
let grant = Grant::builder("tool:weather")
    .connect("api.weather.example:443")
    .files("/srv/cache/weather", giong::grant::Access::ReadWrite)
    .secret(&key, "api.weather.example:443")
    .build()?;

let answer = Scope::with_timeout(Duration::from_secs(10))
    .grant(grant)
    .run(async { run_weather_tool(args).await })
    .await?;
// Inside: connecting to api.weather.example:443 works; connecting anywhere
// else, opening a file outside /srv/cache/weather, starting a process,
// binding a listening socket or using another secret fails with
// GIONG-E0053 / GIONG-E0054, and each decision is in the grant log.
```

## Threat model and what a grant guarantees

**In scope.** Logic-level misuse by code running on a giong worker: a tool steered by a prompt
injection to fetch an attacker's URL or to send a key there; an SSRF through a URL parameter; a
path traversal; a plug-in that tries to start `sh`; DNS rebinding of a granted name to the
cloud metadata address. The attacker controls data and arguments, not machine code.

**Guarantee.** Every effect a granted task makes **through giong's APIs** (and the companion
crates, which go through them) is checked against the grant and the grants of every enclosing
scope, before the effect starts, and refused with a coded error if any of them does not allow
it. A secret held by handle is handed to code only inside a write to a connection whose
destination is the one the grant bound it to.

**Out of scope for the in-process layer, and what covers it instead.**

| Bypass | Why giong cannot see it | Backstop |
|---|---|---|
| `std::net`, `std::fs`, `libc`, a C library | not through giong | the kernel layers below: Landlock and the io_uring restrictions of the 1.6 sandbox, set to the process's ceiling |
| `unsafe` code reading the secret's memory, memory corruption | same address space | a separate process (the confined lane, phase 4) |
| a child process the grant allowed | its own system calls | the child inherits the process's Landlock domain; a grant that allows a program allows what the program can do |
| a descriptor the task was **given** (a `TcpStream`, a `File`, a pool) | holding it is the capability | none needed: that is the capability model. Do not hand a granted task objects it should not use |

The kernel layers act per thread and a giong worker runs many tasks on one thread, so the
kernel cannot tell one giong task from another (see *Kernel backstop*). That is the reason for
two layers: giong's own check is per task and knows host names; the kernel's is per process (or
per confined thread) and cannot be bypassed.

## Model

### Grants and narrowing

A `Grant` is immutable and cheap to share (`Arc` inside, `Send + Sync`). The context of a piece
of work holds a chain of grants, innermost first. An effect is allowed when **every grant in the
chain** allows it. Narrowing is therefore structural: an inner grant that lists a host the outer
one lacks does not widen anything, because the outer grant still refuses it. There is no
intersection algebra to get wrong, and the check for a chain of depth `d` costs `d` lookups
(chains are short: one or two in practice).

`Scope::grant(g)` pushes `g` onto the chain for the scope's body and children. With no grant
in force, nothing is checked: grants are opt-in per scope, and a service that uses none pays
nothing.

### Inheritance: grants follow every task, unlike deadlines

A task-scope deadline is not inherited by a task started with plain `giong::spawn` (it is
detached, by design). A grant **must** be: otherwise `giong::spawn(async { connect(evil) })`
escapes it in one line. So, like a [budget](../../src/budget.rs):

| Started by | Inherits the grant chain |
|---|---|
| `Scope::spawn` (children) | yes (they run on the scope's task, inside its context) |
| `TaskGroup::spawn` | yes (captured in its snapshot with the deadline and task-locals) |
| `giong::spawn`, `Budget::spawn` | yes (the new task is wrapped with the chain at spawn) |
| `Handle::spawn_on` | yes (the chain is `Send`; the remote worker runs the task under it) |
| `spawn_blocking`, `spawn_compute` | the closure runs on a plain thread, where giong's I/O panics (`GIONG-E0011`); `std` I/O there is the kernel backstop's job |
| a task spawned **before** the grant | no: it was not started by granted work |

### Effects and where they are checked

Every check runs once per connection, resolution, open, bind or process, never per byte or per
poll. With no grant in force each site costs one read of a thread-local and one branch.

| Effect | Rule in the grant | Checked in | With what |
|---|---|---|---|
| Resolve a name | `connect("host:port")` (any port of a matching rule) | `lookup_host`, `Resolver::lookup_ip`, `TcpStream::connect` | the name as the program wrote it, lower-cased, trailing dot dropped |
| TCP connect | `connect("host:port")`, `connect("*.suffix:port")`, `connect_net("10.0.0.0/8", port)` | `TcpStream::connect` | the host name when given one; the IP and port otherwise |
| UDP connect, send to an address | same rules | `UdpSocket::connect`, `send_to`, `send_to_with` | IP and port (a datagram has no name) |
| Unix socket connect | `unix("/run/app.sock")` | `UnixStream::connect`, `UnixDatagram::connect` | the path |
| Listen (TCP bind, UDP bind to a port other than 0) | `listen("127.0.0.1:8080")` | `TcpListener::bind*`, `UdpSocket::bind` | the local address; a UDP bind to port 0 is an outgoing socket and allowed |
| Open, metadata, create, remove, rename by path | `files(dir, Access::ReadOnly \| ReadWrite)` | the same choke point the sandbox uses (`fs.rs`, `sandbox_check`) | the path, see *Files* |
| Start a process | `run("/usr/bin/git")` or `run("git")` | `process::Command::spawn` | the program as given to `Command::new` |
| A database session | `database("postgres", "db.internal:5432", "app")` | giong-postgres, giong-mysql, giong-redis `connect` (phase 2) | kind, host, port, database name |
| Use a secret | `secret(&s, "host:port")` | `grant::secret(name)`, `SecretRef::reveal_to(conn)` | the connection's verified destination |
| Resources | `budget(Budget)` | as budgets are today (phase 2) | tasks, memory, I/O in flight, compute |

A refusal is an `io::Error` carrying `GIONG-E0053`, kind `PermissionDenied`, that names the
effect, the target, the grant (by its label) that refused it, and the rule that would allow it:

```
GIONG-E0053: grant "tool:weather" refused to connect to evil.example:443: it allows
connecting to api.weather.example:443. Fix: if this work needs it, add
.connect("evil.example:443") to the grant; if it should not happen, find what asked for
evil.example (the task was started at src/tools/weather.rs:41).
```

### Host names, IP addresses and DNS rebinding

- A rule names a host exactly (`api.example.com`) or a suffix (`*.example.com`, one or more
  labels, never the apex), with a port or `*`. Matching is ASCII case-insensitive on the name
  without its trailing dot. Internationalised names are matched in their `xn--` form.
- Connecting **by name**: the name is checked before it is resolved, so a refused name never
  reaches a name server (a DNS query is itself a way out). `TcpStream::connect("host:port")`
  then connects to the addresses it got itself. `lookup_host` and `Resolver::lookup_ip`
  remember the addresses they return in the grant's *resolution set* (1024 addresses; when full
  it starts again empty) with the rule that matched, so that a library that resolves first and
  then connects to each address (giong-http's client, giong-quic) passes the check for those
  addresses and ports.
- Connecting **by address**: allowed when an `connect_net` rule covers the address and port, or
  the address is in the resolution set for a rule that allows the port.
- **Special addresses** (loopback, link-local including `169.254.169.254` and `fd00:ec2::254`,
  unspecified, multicast, broadcast) are reachable only through a rule that names them: an
  `connect_net` rule covering them, or the host `localhost`. A granted name that resolves to one
  of them (DNS rebinding, a poisoned `/etc/hosts` entry, an SSRF to `metadata.google.internal`)
  is refused with `GIONG-E0053` naming the address. Private ranges (10/8, 172.16/12,
  192.168/16, fc00::/7) are not special: an internal service legitimately resolves there.
- The resolver's own traffic (queries to the name servers, the TCP retry of a truncated
  answer) runs with the grant suspended: the check that matters already happened on the name.
- Search-list expansion (`db` becoming `db.internal` through `resolv.conf`) is not seen by the
  check: the operator configures the list, the rule matches the name as written.

### Files

`files(dir, access)` grants the directory tree under `dir`. At `build()`, `dir` is made
absolute and canonical (`std::fs::canonicalize`, once, at set-up), so that a rule never names a
link. A path operation inside a grant is allowed when:

1. the path, made absolute against the current directory and normalised lexically, is beneath
   a granted directory with enough access (`ReadOnly`: open for reading, metadata; `ReadWrite`:
   everything), and
2. the kernel resolves it without following any symbolic link or `..`: the open is done as
   `openat2(dir_fd, relative_path, RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS |
   RESOLVE_NO_MAGICLINKS)` beneath the granted directory's descriptor, the same mechanism as
   [`fs::Root`](../../src/fs.rs). A link planted inside the granted tree that points outside
   it is refused by the kernel during the open itself, with no window between check and use.

The prototype implements (1) for every operation by path and (2) for opens on Linux, on both
drivers (on epoll, where seccomp may hide `openat2`, the component-by-component `O_NOFOLLOW`
fallback `fs::Root` uses applies). Metadata, remove, rename and create-directory under a grant
are checked lexically only (phase 2 makes them beneath the directory descriptor too); so are
opens on macOS. **On Windows, `giong::fs` does not check grants yet** (phase 2); the network
and process checks hold there.

### Secrets as handles

A `Secret` holds bytes (zeroed on drop, `Debug` prints only its name). The trusted code that
builds a grant binds each secret to destinations: `.secret(&key, "api.example.com:443")`.
Granted code gets a handle, never the bytes:

```rust
let key = giong::grant::secret("WEATHER_KEY")?; // SecretRef, GIONG-E0054 if not granted
let stream = TcpStream::connect("api.weather.example:443").await?;
key.reveal_to(&stream, |bytes| request.extend_from_slice(bytes))?;
```

`reveal_to(conn, f)` gives `f` the bytes only when `conn`'s destination matches a destination
the secret is bound to; otherwise `GIONG-E0054`. giong records a connection's destination when
it connects by name inside a grant that has secrets (recording it costs an allocation, which
work without secrets does not pay); a connection made elsewhere has none, and `reveal_to`
refuses it. `conn` is anything that implements `grant::Destination`, a trait whose
only method returns a `&Peer`, which only giong can make: giong-tls's `TlsStream`, giong-http's
client connection and the database clients implement it by returning their TCP stream's peer.
The companion crates take a `SecretRef` where they take a credential today (an HTTP header
value, a PostgreSQL password, a Redis `AUTH`), so in the normal case the bytes go from the
`Secret` into the connection's write buffer without passing through tool code at all
(phase 2).

The guarantee is about where the program **routes** the secret, which is what a prompt
injection controls: a tool that is told to send the key to `attacker.example` cannot, because
that connection's peer does not match. Code that deliberately copies the bytes out of `f` gets
them; that is visible in review, and `unsafe` code can read process memory anyway (see the
threat model).

### Audit mode

`Grant::builder(label).audit()` refuses nothing: each effect it would refuse is logged as a
decision with `audit: true` and as one JSON line on stderr, as the sandbox's audit mode does.
Use it to find the rules a tool needs, then drop `.audit()`.

## Journal: every decision is an event

Each check that runs under a grant is a decision: the effect, the target, the verdict, the
grant's label. Decisions go to:

1. **The grant log.** A refusal, and an effect a grant in audit mode lets through, is kept in
   full in an in-memory ring of the last 1024 per process (`giong::grant::decisions()` takes
   them). An allowed effect is only counted, on the innermost grant (`Grant::stats()`:
   allowed, refused, audited): the first prototype logged every allowed effect too, and the
   lock, the clock read and two string copies that cost were most of a check (measured:
   +3,700 instructions per connect by address before, +290 after).
2. **The recording**, when record/replay (thread "Add record/replay to Gióng 1.6.x",
   `unstable-record`, E0040-E0049) is recording: one event of the kind "grant decision" in poll
   order. During a replay the check runs again on the replayed inputs and the replay reports a
   divergence (`GIONG-E0042`) if its decision differs: a refused effect can be replayed,
   stepped through, and explained after the fact. The hook exists on that thread's branch
   (`crate::record::note(NOTE_GRANT, |buf| ..)`, event tag 22, one process-wide atomic load
   when not recording; the worker and task come from the event's position in the stream). The
   payload is this module's to encode: verdict, effect kind, rule index, target. Until both
   features are on main, the call is behind `cfg(all(feature = "unstable-grants", feature =
   "unstable-record"))`.
3. **Durable tasks** (thread "Prototype durable tasks in Gióng", giong-durable): the same event
   in the durable journal, so a resumed task resumes under the grant it was started with (the
   grant is recorded by label and rule digest; a resume under a different grant is refused).

## giong-mcp

A new read-only tool, `grants`, lists the grants seen (label, rules, allowed and refused counts)
and the latest decisions, refusals first, each with its coded error text and the line that
spawned the task. An agent debugging "why did my tool fail" reads the refusal and the rule that
would fix it, in the same place it already reads tasks and slow requests. Grants are never
created or widened through MCP: giong-mcp only reads (its existing rule).

On the tool-call boundary, giong-mcp is also where an MCP **server** built on giong can attach a
grant per tool: `giong_mcp::Tool::grant(Grant)` runs each call of that tool in a scope with that
grant (phase 3), so the policy layer of CaMeL/Progent (which decides the grant from the trusted
query) and the runtime layer (which enforces it on every effect) meet in one place.

## Kernel backstop

Linux's mechanisms act on kernel tasks (threads): Landlock domains, per-task io_uring
restrictions (Linux 7.0), io_uring cBPF filters (7.0; `CONNECT` populated from 7.2), seccomp.
A giong worker is one thread running many giong tasks, so the kernel cannot enforce one task's
grant while the next task on the same thread runs under another. The backstop therefore has two
shapes:

1. **The process ceiling** (phase 3). `Builder::grant_ceiling(Grant)` declares the union of
   everything any grant in the process may allow, and is itself the outermost grant of every
   task. The sandbox (`src/sandbox.rs`) turns it into kernel layers: Landlock filesystem rules
   for the ceiling's directories and Landlock network rules (ABI 4, TCP connect and bind by
   port) for its ports, io_uring opcode restrictions (no `IORING_OP_OPENAT` at all when the
   ceiling grants no files), and on 7.2 and newer a cBPF connect filter for the ceiling's
   `connect_net` ranges. Code that bypasses giong is then held to the ceiling, which is what a
   compromise of the whole process could reach anyway. Host names cannot be enforced in the
   kernel, which sees only addresses: that is giong's layer.
2. **Confined lanes** (phase 4). `Scope::grant(g).confined()` runs the scope on a dedicated
   thread of a confined pool, whose Landlock domain and io_uring task restrictions are derived
   from `g` itself: per-scope kernel enforcement, for the cost of a hop to another thread and a
   ring of its own. The fork-template sandboxes of the research report (#5) extend this to a
   separate process when even memory must be isolated.

## Public API (all behind `unstable-grants`)

Additions only; nothing existing changes meaning.

| Item | What it is |
|---|---|
| `giong::grant` | the module |
| `Grant` | an immutable set of allowed effects; `Clone + Send + Sync`; `label()`, `is_audit()` |
| `Grant::builder(label) -> GrantBuilder` | the one way to make a grant |
| `GrantBuilder::connect(&str)` | `"host:port"`, `"*.suffix:port"`, `"host:*"`, `"[v6]:port"`, `"1.2.3.4:port"` |
| `GrantBuilder::connect_net(&str, port: Option<u16>)` | a CIDR range (`"10.0.0.0/8"`), any port when `None` |
| `GrantBuilder::unix(path)` | one Unix socket path |
| `GrantBuilder::listen(&str)` | a local address a listener may bind (`"127.0.0.1:8080"`, `"0.0.0.0:*"`) |
| `GrantBuilder::files(path, Access)` | a directory tree, `Access::ReadOnly` or `Access::ReadWrite` |
| `GrantBuilder::run(program)` | a program `process::Command` may start |
| `GrantBuilder::secret(&Secret, "host:port")` | bind a secret to a destination (several calls bind several) |
| `GrantBuilder::audit()` | refuse nothing, log what would be refused |
| `GrantBuilder::build() -> io::Result<Grant>` | `GIONG-E0004` (`InvalidConfig`) naming the first bad rule |
| `Access` | `ReadOnly`, `ReadWrite` (`#[non_exhaustive]`) |
| `Scope::grant(self, Grant) -> Self` | run the scope under the grant |
| `grant::current() -> Option<Grant>` | the innermost grant in force (for libraries, and to pass on) |
| `grant::check(&Effect) -> io::Result<()>` | the check, for companion crates and libraries with effects of their own |
| `Effect` | `#[non_exhaustive]` enum: `Resolve { host, port }`, `ConnectAddr`, `ConnectUnix`, `Listen`, `Path { path, write, what }`, `Run` (`Database { .. }` in phase 2) |
| `Secret` | `Secret::new(name, bytes)`, `name()`; zeroed on drop; `Debug` shows the name only |
| `SecretRef` | `grant::secret(name) -> io::Result<SecretRef>`; `reveal_to(&impl Destination, f)` |
| `Destination`, `Peer` | the trait a connection implements to say where it goes; `Peer` only giong makes |
| `Decision`, `Verdict`, `grant::decisions() -> Vec<Decision>` | the journal (refusals and audited effects) |
| `Grant::stats() -> GrantStats` | allowed, refused and audited counts |
| `Code::GrantDenied` (`E0053`), `Code::SecretDenied` (`E0054`) | the two new codes |

No question for K is needed before the prototype: every item is behind an unstable feature,
and the one real design choice (grants follow `giong::spawn`, unlike deadlines) is forced by the
security property. The API is reviewed again before the feature is stabilised.

## Cost

Measured with `bench/grants.sh` (raw data in `bench/results/grants/summary.txt`): callgrind
instructions per operation, 2,000 against 4,000 operations, on one io_uring worker, Linux
6.18. A grant's cost is a mode inside `Scope::grant` minus the same mode inside a `Scope`
without a grant.

| Build or mode | connect by address | connect by name | file open | spawn |
|---|---:|---:|---:|---:|
| default (`unstable-grants` off), instructions | 5,035 | 6,878 | 1,811 | 1,080 |
| inside a grant of one rule, added instructions | +290 (6%) | +749 (11%) | +670 (37%) | +171 (16%) |

- **Feature off**: the code is not compiled. `scripts/instr.py check` passes on every row
  (within 0.05% of the baseline), so the default build costs nothing.
- **Feature on, no grant in force**: one thread-local read and a branch per connect,
  resolve, open, bind, process start and spawn. `scripts/instr.py check` on a `bench/instr`
  built with `giong/unstable-grants` passes on every row (the largest change +0.67%). A task
  spawned under a grant is wrapped out of line, as a budget's task is, so each spawned
  future's poll is compiled once (an inline wrapper cost +1.6% on the `channel` row), and
  `TcpStream` grows by one pointer (the peer for secrets, boxed: 8 bytes, not 24).
- **Inside a grant**: the chain check (byte compares of the names, a byte-prefix compare of
  the path, the `openat2` beneath the directory descriptor), counters instead of a log line
  for each allowed effect. **It misses the 1% target.** In instructions the decision costs
  750 for a connect by name and 670 for a file open, against operations of 6,900 and 1,800.
  In wall time, a file open went from 1,000 to 1,113 ns (+11%, median of 15 alternating
  runs); a loopback connect's run-to-run spread in the container (about 10%) is larger than
  the grant's cost, so only its instructions are resolved, and over a real network a
  connect takes a round trip. A spawn under a grant costs +171 instructions (the wrapper's
  allocation). What is left to cut: the allocation of the `open_how` for each open, the
  rule lookup (`file_rule_for`, 90 instructions), and for a name the admission of the
  resolved addresses. Phase 2 can cache the decision per (grant, host) and per directory
  descriptor.

## Measuring it

- `scripts/instr.py` with the feature off (must be 0) and on without a grant (within 1%).
- `bench/grants.sh`: loopback TCP connects (by address and by name), file opens and spawns,
  plain, inside a `Scope`, and inside `Scope::grant` (`RULES=10` or `100` for a longer
  grant with the matching rule last); instructions by callgrind and the median wall time of
  seven runs; `OFF=1` adds the build without the feature. Raw data in
  `bench/results/grants/`.
- Security tests (`tests/grant.rs`): each effect allowed and refused; narrowing; inheritance
  through `spawn`, `TaskGroup::spawn` and `spawn_on`; DNS rebinding to loopback and to
  `169.254.169.254`; a symbolic link planted inside a granted directory; a secret revealed to
  the bound host and refused for another; audit mode.
- Later, the research report's measurable win: attack success on an AgentDojo- or MCP-style
  suite whose tools are giong tasks, with grants off and on, including the "tool opens its own
  socket" case that wrapper-only enforcement misses.

## Phases

1. **Prototype (this pull request, draft).** The design; `giong::grant` with the builder,
   chain checks, inheritance, TCP/UDP/Unix/listen/files/process checks, special addresses and
   the resolution set, secrets and `reveal_to` for `TcpStream`, the decision log, the two codes,
   tests, cost measurements.
2. **Companion crates.** `Destination` for giong-tls, giong-http's client, the database
   clients; `SecretRef` accepted for credentials; `database(...)` rules; pools as capabilities
   (a pool opens its connections outside the caller's grant, since handing a task the pool is
   handing it the target); budgets on grants; metadata/remove/rename beneath the directory
   descriptor; the record/replay event.
3. **giong-mcp and the ceiling.** The `grants` tool, `Tool::grant`, `Builder::grant_ceiling`
   compiled into the sandbox's Landlock and io_uring layers.
4. **Confined lanes**, then fork-template processes (research report #5), and the AgentDojo-
   style measurement.

## Prior work

- Debenedetti et al., *Defeating Prompt Injections by Design* (CaMeL), arXiv 2503.18813, 2025.
- Shi et al., *Progent: Securing AI Agents with Privilege Control*, arXiv 2504.11703, 2025-26.
- *PACE: Provenance-Aware Capability Enforcement for Tool-Using LLM Agents*, arXiv 2610.01349.
- Obelisk (2026): secrets injected by the host into a Wasm guest's outgoing requests.
- Linux Landlock (ABI 4 network rules), per-task io_uring restrictions and cBPF filters
  (7.0-7.2); giong's 1.6 sandbox (`src/sandbox.rs`).
- Capsicum and the object-capability tradition: holding a descriptor is the right to use it.
