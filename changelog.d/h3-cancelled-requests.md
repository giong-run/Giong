### Security

- **giong-http**: an HTTP/3 request the client cancels (`STOP_SENDING` on its stream, RFC 9114
  section 4.1.1) drops its handler at once, as over HTTP/2. Before, the handler of a request
  received whole ran to its end and kept the stream's credit, so a client could cancel requests
  as fast as it sent them and leave all their work running: the rapid reset of CVE-2023-44487
  carried over to HTTP/3, bounded only by the stream limit. Found by the new known-attack suite
  (`giong-http/tests/attacks`, `docs/ATTACKS.md`).
