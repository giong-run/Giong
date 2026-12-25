### Fixed

- **giong-http**: a streamed request over HTTP/3 whose server answered before the first piece of
  its body lost that body: the client reset the stream, `RequestBody::send` failed and the
  response was cut. An exchange in which the server speaks first failed each time.
- **giong-http**: the HTTP/3 client reads the response while it writes a body held in memory
  (`RequestBuilder::body`), as over HTTP/2. With a server that answers while it reads, an echo for
  one, each waited for the other once the windows were full, until a timeout, and other requests
  of the connection could wait with them. `send` still returns once the body is out.
  `send_streaming` returns with the head of the response now, and the last `chunk` waits for the
  body: a response dropped before its end, also one without a body, cancels what is left of it.
- **giong-http**: a server that answers an HTTP/3 request whole, and neither reads the rest of its
  body nor says so, no longer holds that body until the request's timeout. Each is let go once the
  server has taken nothing of it for five seconds, or up to a minute while the connection is busy,
  and `send` returns the answer then.
- **giong-http**: an HTTP/3 server that stops a streamed request body (`STOP_SENDING`) and says
  nothing more no longer costs the whole timeout: a request it rejected unprocessed is sent again
  at once if nothing of the body was taken, and after another error code the client waits five
  seconds for an answer.
