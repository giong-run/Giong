### Fixed

- **giong**: a name lookup whose future is no longer polled does not stop the others. A worker asks
  the servers for a name once at a time, and the first lookup did that inside its own future: every
  later `TcpStream::connect` or `lookup_host` of that name on the worker waited for it without a
  limit. The servers are now asked by a task of its own. A lookup that is dropped leaves it to the
  others that wait, which do not ask again, and the last one to be dropped ends it.
- **giong-http**: a client request whose future is no longer polled (kept after a `select!` that went
  on with something else, say) does not stop the client's other requests to the same origin. The
  first request to an HTTP/2 or HTTP/3 origin, and to an `https` one not known yet, opened inside
  its own future the connection that all others wait for, and they failed when their time was up.
  Such a connection is now opened by a task of its own. If the request that needed it first is
  dropped, it goes on for the others that wait; when none is left, it is given up. Nor is the room
  that a finished request leaves on an HTTP/2 connection lost with a waiting one that is not polled:
  the next in line is told of it.
- **giong-http**: a client request whose time is up says so when no connection to the server could be
  opened. If it had spent the time in line behind others that failed to connect, its error only said
  that the server may be slow.
- **giong-redis**, **giong-postgres**, **giong-mysql**: a pool connects again once the server is back,
  whoever waits for it. After a failed connect it makes one attempt at a time, and the attempt ran
  in the future of the task that asked first: polled once and then only kept (in a set of futures
  whose task does something else, say), it stopped every other command, statement, `take` and `get`
  of the pool. Attempts now run in a task of the pool's own, and a connection that its task does not
  come for serves the others.
- **giong-redis**, **giong-postgres**, **giong-mysql**: a `take` or `get` that waits in line and is no
  longer polled does not stop those behind it, nor, in a pool of one connection, the commands and
  statements. They passed over the free connection until their wait timeout. Now the task that does
  not take it when woken is left out, and has its place back when it is polled again. The same
  holds in giong-postgres for a statement that waits for room (`Pool::max_pipeline`); a statement
  that waited behind it already goes on within a second.
- **giong-redis**, **giong-postgres**, **giong-mysql**: the error of a pool's wait timeout
  (`GIONG-E3209`, `GIONG-E3009`, `GIONG-E3109`) says when no connection is open, when one is being
  opened, and with what error the last attempt failed. With a server that did not answer it said
  `all 8 are taken` and advised a larger `max_size`, though none was open.
- **giong**: on epoll and kqueue a worker's table of sockets takes the same memory for the same number
  of them. It was up to twice as large (80 bytes for each place) by which of a program's first two
  sockets was registered first.
