### Added

- **giong-mcp-server** (in the repository, not on crates.io yet): a library for writing MCP
  servers on giong. A tool is an `async fn`; the JSON Schema of its arguments comes from the
  argument type's own `Deserialize`, without macros, and arguments are read strictly, with a
  hint for the model when a name is misspelt. Over Streamable HTTP and stdio, for MCP 2026-07-28
  and the three versions before it. Prompts, resources and questions to the user follow before
  its first release.
- **giong**: `error::Code` has the codes of giong-mcp-server, `GIONG-E4500` to `GIONG-E4504`.
