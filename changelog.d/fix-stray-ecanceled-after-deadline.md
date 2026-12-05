### Fixed

- **giong**: on io_uring, a receive (or any other operation) could fail with a raw
  `ECANCELED` that nobody asked for, about once in a million operations under load
  ([#724](https://github.com/giong-run/Giong/issues/724)). When a scope's deadline fired just
  as its operation finished by itself, the kernel's deferred cancel for that deadline
  (recent kernels, such as 6.18, run deferred task work in batches) could reach the next operation
  that reused the same slot. Operations with a linked deadline now carry a tagged
  `user_data` with a generation of its own, so a late cancel finds nothing.
