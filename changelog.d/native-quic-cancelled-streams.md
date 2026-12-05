### Fixed

- **giong-quic**: on the native engine (`unstable-native-quic`), a stream the peer cancels
  with RESET_STREAM or STOP_SENDING while the application holds it gives its stream credit
  back once the application lets it go, and so does a stream the application stops reading.
  Such streams stayed until something read them: after as many cancelled requests as the
  stream limit (100 by default), a client could open no more streams. The bytes they held
  unread also come back to the connection's flow-control window. MAX_STREAMS, sent in batches
  of an eighth of the limit, now also goes at once when the peer is that close to its limit or
  sends STREAMS_BLOCKED: a peer that used its whole limit at once was held 4 streams short for
  good.
