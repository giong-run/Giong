### Security

- **giong-tls** (`unstable-handoff`): `TlsStream::detach` no longer frees copies of the
  connection's keys and traffic secrets without zeroing them first: its check wrote them to a
  buffer it threw away, and the state's own buffer grew after they were in it.
