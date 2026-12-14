### Fixed

- **giong-http**: with `Server::handoff_path` (the `unstable-handoff` feature), an old
  process no longer closes connections it was handing over when it is paused at shutdown
  for longer than `shutdown_linger` (a busy machine), nor a connection whose request takes
  longer than that to answer. The serving future ended once the linger was over, and with
  the runtime's default `shutdown_grace` of zero the hand-over ended with it. It now ends
  once every connection that can move has moved or closed (HTTP/2 and WebSocket
  connections close as before, without being waited for), or `write_timeout` after the
  linger ([#933](https://github.com/giong-run/Giong/issues/933)).
