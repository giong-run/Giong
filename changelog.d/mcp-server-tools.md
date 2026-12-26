### Added

- **giong-mcp-server** (in the repository, not on crates.io yet): a library for writing MCP
  servers on giong. A tool is an `async fn`; the JSON Schema of its arguments comes from the
  argument type's own `Deserialize`, without macros, and arguments are read strictly, with a
  hint for the model when a name is misspelt. Over Streamable HTTP and stdio, for MCP 2026-07-28
  and the three versions before it. Prompts, resources and questions to the user follow before
  its first release.
- **giong**: `error::Code` has the codes of giong-mcp-server, `GIONG-E4500` to `GIONG-E4504`.

### Fixed

- **giong-http**: several tasks may send pieces of one streamed body at once
  (`BodySender::send`). Before, only the last of those waiting for room was woken, and the
  others waited for good ([#1153](https://github.com/giong-run/Giong/pull/1153)).
