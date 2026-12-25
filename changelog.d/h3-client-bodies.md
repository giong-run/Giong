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
  body nor says so, no longer holds that body for good. Each is let go once the server has taken
  nothing of it for five seconds, or up to a minute while the connection is busy. `send` returns
  the answer then, not a timeout, and also if the connection is lost before the rest of the body
  is out. For a streamed body whose response was dropped,
  `RequestBody::send` fails: it waited for as long as the connection lasted, and a few such bodies
  took the window from all other requests.
- **giong-http**: a streamed HTTP/3 request body ends as soon as its response fails or times out,
  not only when the program drops the `StreamingResponse`.
- **giong-http**: an HTTP/3 server that stops a streamed request body (`STOP_SENDING`) and says
  nothing more no longer costs the whole timeout: a request it rejected unprocessed is sent again
  at once if nothing of the body was taken, and after another error code the client waits five
  seconds for an answer. A request with its body in memory failed at once after such a code, and
  the answer, a 413 for one, was thrown away: it waits those five seconds too.
- **giong-http**: an HTTP/3 client with `ClientBuilder::qpack_table_size` and early data
  acknowledges the server's QPACK insertions also after the server refused that data. A request
  given up in it had ended the stream the client says this on, for as long as the connection
  lasted, or was reported as a later request, which has its stream's number now.
- **giong-http**: an HTTP/3 server with `Server::qpack_table_size` tells the client's encoder of
  every request it does not read to its end (reset, answered early, refused), not only of those
  whose headers are too large or wait too long. The encoder kept what such a request may refer to
  in the table for as long as the connection lasted.
