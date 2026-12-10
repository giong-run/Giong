### Changed

- **giong-cli**: the agent skill `giong ai init` writes points at `giong::sync` (locks,
  semaphores, `watch`, `broadcast`) instead of Tokio's `sync` module, `giong::time::interval`,
  giong-http's WebSocket, and giong-web's metrics, rate limits, JWT, multipart and OTLP
  middleware ([#834](https://github.com/giong-run/Giong/pull/834)).
