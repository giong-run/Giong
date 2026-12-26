### Fixed

- **giong**: several `IpcListener::accept` at once: a handshake that ends wakes one that still
  waits. When the one that had looked last was dropped, or two handshakes ended together,
  the others could wait for good beside a channel ready to be taken. So could the last of
  several, for the next connection, when 64 handshakes had been under way at once and the
  others had ended or been dropped since.
