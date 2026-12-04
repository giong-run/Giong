### Security

- **giong-tls**, **giong-quic**: the post-quantum half of X25519MLKEM768 (giong's own
  ML-KEM-768 and SHA-3) is checked for constant time on every change, as the compiler
  builds it with the release profile: run under Valgrind's memcheck with its secrets
  marked undefined, it takes no branch, conditional move or memory address from a secret,
  and contains no division instruction (`scripts/ct.sh`). Key generation, encapsulation,
  decapsulation of valid and changed ciphertexts, and SHA-3/SHAKE pass; planted leaks (a
  branch in the decapsulation's final selection, a division in compression) are caught.
