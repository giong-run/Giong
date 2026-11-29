### Added

- **giong**: capability grants on task scopes, behind the unstable `unstable-grants` feature
  (off by default, compiled out without it). `Scope::grant(Grant)` limits what a task and
  everything it spawns may reach: hosts and ports by name (checked before the DNS query, and a
  granted name that resolves to a loopback, link-local or metadata address is refused), address
  ranges, Unix sockets, listening ports, directories (opens on Linux go through `openat2`
  `RESOLVE_BENEATH`, so a symlink cannot leave the directory), programs, and secrets that are
  only revealed to the destination they are bound to. An inner grant only narrows. A refusal is
  `GIONG-E0053` (`GIONG-E0054` for a secret), journaled in `giong::grant::decisions()`; audit
  mode refuses nothing and logs what it would refuse. Design: `docs/design/capability-grants.md`.
  Cost inside a grant (callgrind): +290 instructions per connect by address, +749 per connect by
  name, +670 per file open (+11% wall time), +171 per spawn; none without the feature.
