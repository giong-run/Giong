### Fixed

- **giong-http**: several tasks that read clones of one `BodyStream`, or share one `BodySender`
  (events, and a heartbeat between them), are all woken. Only the last one to wait was: another
  could wait for ever, even after the body ended or the client went away.
