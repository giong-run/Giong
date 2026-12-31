### Added

- **giong**: `grant::check`, `grant::Effect` and `grant::is_refusal` are in every build, so that a
  library asks a capability grant before an effect of its own without a feature that somebody could
  forget. Without `unstable-grants` they allow everything and cost nothing. `is_refusal` finds the
  refusal of a grant in any error that passes on its source, whatever crate wrapped it. They are a
  draft until capability grants are stable (docs/STABILITY.md), and the documentation shows them with
  `unstable-grants` alone.

### Changed

- **giong** (`unstable-grants`): `Effect` is opaque and `check` takes it by value:
  `check(Effect::connect(addr))`, and so `connect_unix`, `listen`, `read`, `write` and `run`, which
  takes the `std::process::Command` as it will be started. A name is no effect any more: look it up
  with `giong::net::lookup_host` and ask about the address. The error of a refusal has a source.
- **giong-http**, **giong-mcp**, **giong-tls**: the checks of a capability grant are in every build.
  The client's requests, the address of the MCP server and the engines of the launch helper were
  checked only with the crate's own `unstable-grants`, which is for secrets alone now, and in
  giong-mcp for the `grants` tool.
