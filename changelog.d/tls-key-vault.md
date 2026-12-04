### Security

- **giong-tls**: a key vault for TLS 1.3 records, off by default: `TlsAcceptor::key_vault` and
  `TlsConnector::key_vault` with `KeyVault::Preferred` or `KeyVault::Required` (`GIONG-E2014`
  without PKU, `GIONG-E2015` for a connection whose keys rustls keeps), or `GIONG_TLS_VAULT=on`. The
  record keys (expanded AEAD keys, key bytes and IVs) and a server's traffic secrets move into
  memory that an ordinary read cannot reach: pages tagged with a memory protection key (Intel
  and AMD PKU) that the thread's PKRU register denies except while records are sealed or
  opened, from `memfd_secret` where the kernel allows it (out of the kernel's direct map, never
  swapped or dumped) and sealed with `mseal`. A buffer over-read or a use-after-free anywhere
  else in the process faults instead of reading a key. Each thread has its own key and arena;
  one PKRU gate covers every record of one read or one write. Without PKU (arm64, Valgrind)
  the vault keeps `memfd_secret` and the sealing; without `memfd_secret` it keeps PKU on
  ordinary pages.
