### Added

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
