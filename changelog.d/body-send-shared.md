### Added

- **giong-http**: `BodySender::send_shared(piece: Arc<[u8]>)` sends a piece of a streamed body from
  an allocation that other bodies may be sending too, so that an event rendered once goes to
  thousands of subscribers without a copy for each. It is `send` in every other respect. Over plain
  HTTP/1.1 (and kernel TLS) a piece of 4 KiB or more is written from where it is; HTTP/2, HTTP/3 and
  TLS in the process copy or encrypt what they are sending at the moment, and leave the rest where it
  is. Measured against `send(frame.to_vec())` with 2,000 subscribers over loopback, an event of
  64 KiB takes 65% less server CPU per delivery over HTTP/1.1 (38% with 10,000 subscribers), 42%
  less over HTTP/2 and 25% less over TLS; one of 4 KiB takes 26% less over HTTP/1.1 and about the
  same over the others; one of 200 bytes the same everywhere. With 4,000 subscribers that have
  stopped reading events of 64 KiB, the process holds 119 MiB instead of 798
  ([#1181](https://github.com/giong-run/Giong/issues/1181), thanks to
  [@concacotdua](https://github.com/concacotdua)).

### Changed

- **giong-http**: an HTTP/2 stream lets go of a piece of a streamed body as soon as it is in the
  connection's output, not when the next piece comes: a quiet event stream no longer keeps its last
  event in memory.
