### Security

- **giong**: `IpcListener`: a client that handed over blocking eventfds, already full, stopped the
  worker thread that woke it, and every task on it. The listener makes them non-blocking when
  the channel opens. The flag belongs to the open file, which the client shares, so a client can
  still clear it later: let only processes you trust connect to the socket.
