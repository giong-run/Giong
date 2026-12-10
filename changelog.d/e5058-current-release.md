### Fixed

- **giong-cli**: the fix of `GIONG-E5058` (the service's giong-mcp has no `routes` tool) names
  the command's own release (`giong-mcp = { version = "1.6", features = ["web"] }`) rather
  than 1.5, and says that a gRPC service has no giong-web routes to list.
