### Fixed

- **giong**: `signal::listen` works again after a first call that failed. A first call made while
  the process had no free file descriptor made every later one fail with the same error, for the
  life of the process. Now the next call tries again.
- **giong**: a child process that is dropped while it runs no longer takes up an operation of the
  `Budget` of whoever dropped it. The task that waits for its exit held one until then, so with
  `Limits::io` a few such children stopped all I/O of the budget.
- **giong-tls**: `ktls_support` no longer remembers a probe that could not be made. If the process
  had no free file descriptor at the first call, kernel TLS was unavailable for its whole life, and
  `Ktls::Required` failed. Now the next call probes again; what the kernel answered is still asked
  for only once.
- **giong-postgres**, **giong-mysql**: a pool connects again once the machine's certificate
  authorities can be loaded. If they could not be at its first connection (no free file descriptor,
  a file not there yet), every later connection of the pool failed with that error. Now each
  connection tries again until they have been loaded once.
- **giong-tls**: `TlsConnector::with_system_roots` and `system_roots` fail with `GIONG-E2002`, which
  has the system's error, when a directory of certificates (`SSL_CERT_DIR`, or `/etc/ssl/certs`
  without a bundle) cannot be read for want of a file descriptor. They reported that the machine has
  no certificate authorities, or went on with only some of them.
- **giong-mysql**: a statement whose future is no longer polled does not stop the others of its
  connection when the server is at its `max_prepared_stmt_count`. Prepares take turns there, and
  such a statement kept its turn for good. Each of these prepares now runs in a task of its own.
- **giong-redis**: a `Cluster` command whose future is no longer polled does not stop the others. The
  first command for a node opened the connection inside its own future, and the first one that
  needed the slot map read it there; all others waited for that without a limit. Both now run in a
  task of their own.
- **giong-http**: a server that starts while the process has no file descriptor to spare looks again
  later for the container's memory limit and the memory left. It kept that one failure for the life
  of the process: `min_free_memory` and the default of `max_buffered_request_bytes` then went by the
  machine's memory, or by none, and no longer protected a container from the OOM killer.
- **giong-http**: one `https` request of a client made while the machine's certificate authorities
  could not be loaded no longer makes every later one fail, on every clone of the client, with
  `no certificate authorities to check HTTPS servers against`. They are loaded by the next request,
  and kept once that worked.
- **giong-http**: a server with a short `max_queue_delay` lowers the delay that its worker goes by for
  as long as it accepts connections or has one open. It did for good: once a server with 5 ms had
  served one request and ended, another on the worker with 2 s refused most of its requests under
  load. A second runtime on the same thread also measures the delay; the worker did not if the first
  runtime had ended while it was measuring.
- **giong-http**: what is sent on a WebSocket is written outside the budgets (`giong::budget`) of the
  tasks that send on it. The first to queue a frame wrote for all: with its `Limits::io` used up by
  another operation, nobody's messages went out until that one was done. On Windows, the task that
  keeps the buffers of large uploads is outside the budget of the first upload too.
- **giong-http**: `Client::websocket` with a `ws://` URL goes through an HTTP proxy in a `CONNECT`
  tunnel, as `wss://` does and RFC 6455 asks for. The upgrade request was sent to the proxy itself,
  without the proxy's credentials, and proxies refused it.
- **giong-web**: a process whose first log line comes while it can start no thread (a container at its
  PID limit) still logs. Starting the thread that writes the log was tried once, so no line came out
  for the life of the process, and `flush_logs` waited its 2 s in vain. Now the worker writes such a
  line itself, and the next one tries again to start the thread.
- **giong-web**: a log line of more than 1 MiB (an error with a very long cause), which is dropped, no
  longer holds up the lines after it. Those of the same worker waited until 64 KiB were there or
  another thread logged. The `log_dropped` line names the right worker, also when its thread had
  logged before the runtime started.
- **giong-web**: `middleware::Otlp` exports in every runtime of a thread. Only the first one did: after
  it had ended, a later `block_on` on the same thread sent no spans and said nothing, with the same
  middleware or a new one. The span of a request that ends outside a runtime, such as one dropped
  after it, is counted in `giong_otlp_spans_dropped_total` and reported with `GIONG-E1219`. A clock
  that is set back no longer silences these reports until it is where it was.
- **giong-mcp**: on Windows, a first start of Winsock that fails is tried again when the server looks
  whether a Unix socket is stale. It was taken as done, and a stale socket then as one in use.
