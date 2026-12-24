### Added

- **giong-cli**: `giong mcp` speaks MCP 2026-07-28, the version without an `initialize`
  handshake, beside 2025-06-18 and older. An agent that speaks only the new version could not
  use it before.

### Changed

- **giong-mcp**: a request with more than one `MCP-Protocol-Version` header, or one that is not
  ASCII, gets `400` with `-32020`. Of several, the first one counted before.
