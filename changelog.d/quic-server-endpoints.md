### Changed

- **giong-quic**: endpoints of one `ServerConfig` at several addresses have a stateless reset
  key each. `ServerConfig::stateless_reset_key` is that of the first address bound, the others
  are made from it and from how many addresses came before: bind them in the same order on
  every server that shares the key, and after a restart. See Security below.

### Fixed

- **giong-quic**: a service may bind its new `Endpoint` before it drops the old one on the
  same worker. The kernel spreads the old one's clients over both sockets, and the new
  endpoint answered their packets with a stateless reset, which cut about half of the live
  connections of a server with one worker. The old endpoint also refused new clients for as
  long as its last connections went on. Connection IDs now say which of a worker's endpoints
  they belong to, each passes on what is the other's, and a closed endpoint passes new clients
  on to an open one.

### Security

- **giong-quic**: one client can no longer keep all others out of a server. An endpoint holds
  1,024 connections its application has not accepted yet, handshakes included, and refused
  every client past them. Each packet of an unfinished handshake started its idle timeout
  again, so one machine could hold every place for as long as it liked. A handshake now has 30
  seconds, whatever the client sends. When no place is free, a connection that is over gives
  way first, then one of the address or network that holds the most places, then a handshake
  more than three seconds old. This is in the default engine; the native one
  (`unstable-native-quic`) does not have it yet.
- **giong-quic**: endpoints of one `ServerConfig` bound to different addresses no longer give
  away each other's stateless reset tokens. Who saw a client's packets could send one to
  another address of the server and use the answer to end the connection (RFC 9000, section
  21.11).
