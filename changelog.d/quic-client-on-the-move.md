### Security

- **giong-quic**, **giong-http** (HTTP/3 servers), on the default QUIC engine: a client cannot
  have the server flood other addresses any more. It needed a connection of its own, or in the
  third case only a first packet, and a network that lets it forge source addresses (RFC 9000,
  section 8.1, allows a server to send three times what came from an address that has not
  answered):
  - The server sent 2,526 bytes to each address a packet of the client's named as its source, for
    as little as 33 bytes: 5,000 packets with 5,000 forged sources drew 12.6 MB. It also kept 391
    bytes of memory for each packet, without a limit, as long as the client acknowledged nothing.
    A client is now followed to eight addresses in a row from which it does not answer, and to
    one more each second, and each gets one datagram (1,200 to 1,452 bytes) at first, or three
    times what came from it.
  - A packet that only asks for an answer (PATH_CHALLENGE) drew 1,200 bytes for 35, to any number
    of addresses. The answer now goes only where at least 400 came from.
  - What a client sent from its own address raised the limit for the one it had forged: 7,400 bytes
    went to it for 1,200 at the start of a connection, 13,200 for 1,516 later, and more for more.
    Only what came from an address counts for it now.

  A client that answers, as each one does after a change of its network or port, is followed as
  before, but never from another machine to a loopback address, where a program of this one
  listens. One whose packets go out by several addresses in turns is answered at one of them while
  it changes more often than answers take, and all that it sends is read. Affected: servers since
  1.3.0.
