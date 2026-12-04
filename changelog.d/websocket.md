### Added

- **giong-http**: WebSocket (RFC 6455) behind the new `websocket` feature, for the server
  (`websocket::upgrade`, `websocket::is_upgrade`, `Config`, `WebSocket`, `Message`,
  `Frame`, `CloseCode`, `CloseFrame`) and, with `client`, for the client
  (`Client::websocket(url)` and `WebSocketBuilder`, over TCP or TLS), with
  permessage-deflate (RFC 7692) on giong-flate (`Compression::Off`, `Shared` or
  `Dedicated`) and no third-party crate. giong answers pings, pings quiet peers and
  closes those that stay quiet, fails peers that break the protocol with the right close
  code, checks the `Origin` of browsers (same host by default), limits message size and
  the queue for slow peers, sends one encoded `Frame` to many connections without a copy
  each, and writes the answers to a burst of messages at once. New codes `GIONG-E1125` to
  `E1134`. Every case of the Autobahn TestSuite passes, server and client, in every
  compression mode (`giong-http/autobahn/`); the frame parser has a fuzz target. Benchmarks
  against Bun, fastwebsockets, tokio-tungstenite and gorilla/websocket:
  `bench/websocket.sh`, results in `bench/results/websocket/`.
- **giong-web**: the `websocket` feature re-exports giong-http's `websocket` module for
  routes.
- **giong-flate**: `Deflate::flush`, a sync flush that ends the output on a byte boundary
  so that what was compressed so far decodes on its own (as zlib's `Z_SYNC_FLUSH`), and
  `Deflate::with_window`, a compressor whose matches reach back at most `1 << bits` bytes,
  for a peer with a smaller window.
