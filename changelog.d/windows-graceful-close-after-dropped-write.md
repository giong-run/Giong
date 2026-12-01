### Fixed

- **giong**: on Windows, a stream dropped right after a write was dropped mid-send now ends
  with a FIN, as on Unix, instead of resetting the connection: its close waits up to 10 s for
  the send left running in the kernel, then resets a peer that is still not reading
  ([#587](https://github.com/giong-run/Giong/issues/587)).
