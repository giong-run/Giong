### Fixed

- **giong-http**: a streamed request over HTTP/3 whose server answered before the first piece of
  its body lost that body: the client reset the stream, `RequestBody::send` failed and the
  response was cut. An exchange in which the server speaks first failed each time.
