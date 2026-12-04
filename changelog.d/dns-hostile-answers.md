### Security

- **giong**: the DNS resolver sizes the records it reads by the bytes of the answer, not by the
  count in its header: a spoofed 30-byte answer claiming 65,535 records reserved 3.2 MB before it
  was dropped (the pattern of hickory-proto's RUSTSEC-2026-0491), now 31 KB. Duplicate addresses
  in a large answer are dropped by a set, so an answer of 4,000 records costs 0.7 ms instead of
  4.1 ms. Found by the new known-attack tests (`tests/attacks_dns.rs`, `docs/ATTACKS.md`), which
  also hold forged datagrams before the answer, CNAME loops and chains, compression pointer
  loops and answers truncated over TCP to their bounds.
