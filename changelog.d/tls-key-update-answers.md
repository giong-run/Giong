### Security

- **giong-tls**: a peer that asks for key updates again and again (`KeyUpdate` with
  `update_requested`) while it never reads no longer makes the connection queue an answer per
  request: as RFC 8446 section 4.6.3 allows and rustls does, requests that arrive while an
  answer waits and no data was sent change nothing more. Before, giong-tls' own record layer
  queued a 27-byte record per request, without bound: 310,000 requests held 8.4 MB, now 66 KB
  (the input not yet read). Found by the new known-attack tests
  (`giong-tls/src/records/tests/attacks.rs`, `giong-tls/tests/attacks.rs`, `docs/ATTACKS.md`).
