### Fixed

- **giong-http**: a WebSocket server that broadcasts small frames with `WebSocket::queue` no
  longer collapses when it is pushed past what one core can write. Each frame was queued on
  every connection as a piece of its own, and each write of 64 pieces moved all the others, so
  the further behind a connection was, the slower it was written: in a 1,000-user chat room on
  one core, 12,000 messages/s offered delivered 0.57M messages/s at 1.5 GB RSS. Small frames
  are now copied onto a few buffers per connection that each write takes whole, and
  `max_queued_bytes` bounds the memory a queue really holds: the same load delivers 11.9M
  messages/s at 16 MB, against Bun's 8.3M (69% of what was offered) at 79 MB
  ([#793](https://github.com/giong-run/Giong/issues/793)).

### Changed

- **giong-http**: a frame queued by a WebSocket broadcast is written in the same turn of the
  event loop, together with every frame the turn's other tasks queue for that connection, not
  one turn later: the median time from a chat message to its delivery to 1,000 users at 1,000
  messages/s goes from 4.7-6.2 ms to 2.9-3.5 ms (Bun: 2.9 ms).
