### Added

- **giong-gateway**: signed receipts, off by default: `Builder::receipts(Receipts::new(key,
  log_dir))` (`"receipts"` in the configuration file). Every answer an engine gives
  carries a `giong-receipt` number; once a second the gateway signs the Merkle root
  (RFC 6962 hashing) of that second's answers with ML-DSA-65, Gióng's own post-quantum
  signature. `GET /v1/receipts/{n}` gives a receipt (the SHA-256 of the request and of
  the answer, model, engine, status, tokens, time, its path to the root and the
  signature), `giong-gateway verify-receipt` checks one offline, and every signed batch
  goes to `receipts.jsonl` in the log folder. Receipt and batch numbers go on after a
  restart (`numbers.json` in the log folder). Any caller the gateway lets in can read any
  receipt by its number. New codes `GIONG-E4416` (receipts cannot
  start) and `GIONG-E4417` (no such receipt).
