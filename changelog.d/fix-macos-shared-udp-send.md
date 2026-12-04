### Fixed

- **giong**: on macOS, a UDP send on a port the workers share could wait for ever, so a
  server's reply was never sent. The workers' sockets of a port are duplicates of one socket
  there, and a send that met another worker's send holding the socket's send-buffer lock
  failed with `EAGAIN` (because giong passed `MSG_DONTWAIT`) while the socket had room; no
  "writable" event ever follows. Sends on macOS no longer pass `MSG_DONTWAIT`, which never
  kept a send from waiting there anyway (the socket's non-blocking mode does), UDP sockets
  are non-blocking from the start, and a UDP send that still gets `EAGAIN` is tried again
  on a timer (1 ms, doubling to 32 ms) until the kernel takes it.
