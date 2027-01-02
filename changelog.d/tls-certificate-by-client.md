### Added

- **giong-tls**: a Merkle Tree Certificate in a `Certificates` set goes to the clients that can
  check it: those that name its authority in the TLS extension `trust_anchors`, as Chrome does.
  Everyone else gets the ordinary certificate for the same name, in whichever order the two were
  added. Before, the first one went to everybody, and with the Merkle Tree Certificate first
  Python, curl and Go could not connect.

### Fixed

- **giong-tls**: with two certificates for one name (ECDSA and RSA, say), a client gets the first
  whose signatures it can check. Before, it got the first of the two, and a client that did not
  know that kind of key could not connect.
