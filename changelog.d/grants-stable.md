### Added

- **giong**: capability grants are stable, behind the feature `grants` (off by default and compiled
  out). `Grant::builder("plugin:weather").connect("api.weather.example:443").build()?` says what a
  piece of work may reach, and `grant.scope(|| work()).await` runs it under that: hosts and
  addresses, ports to listen on, directories, Unix sockets and programs, and nothing else.
  docs/STABILITY.md has what is promised for the rest of 1.x, and docs/guides/grants.md how to use
  them. Secrets, the journal of refusals, the counts and the effect manifest of the process stay
  behind `unstable-grants`, which turns `grants` on. Take the companion crates of the same release or
  newer ones: an older one builds with this giong and does not ask the grant everywhere.

### Changed

- **giong**: without `unstable-grants` a grant keeps no counts and no journal. The refusal itself
  (`GIONG-E0053`) and the lines of an audit grant are the same with both features.
