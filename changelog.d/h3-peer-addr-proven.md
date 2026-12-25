### Security

- **giong-quic**, **giong-http**: `Connection::remote_addr`, and with it `Request::peer_addr`
  over HTTP/3, names an address only once the client has answered from it. A client moves to
  another address without a new connection (RFC 9000, section 9), and the address on its newest
  packet was taken for its own at once. That address can be forged, so a client that could
  send packets with a forged source address could have a request of its own handled as another
  address's: what decides or counts by address (an allow list, `RateLimit` by IP address, the
  access log) saw the wrong one. HTTP/3 servers since 1.3.0 are affected, HTTP/1.1 and HTTP/2
  are not. Update; there is no setting that avoids it.

  A client that does move is seen at its new address after about one round trip, and at its
  old one until then, or for as long as it does not answer. Requests in 0-RTT early data,
  which a server takes only if told to, still come before anything has proven their address.
