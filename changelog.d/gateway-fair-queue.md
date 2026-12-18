### Added

- **giong-gateway**: `Model::queue_order` (`"queue_order"` in the configuration file) with
  `QueueOrder::FairByKey`, off by default: a free slot goes to the waiting request whose
  API key has been served the fewest tokens, answer tokens counting twice (virtual token
  counter), so a quiet key is not stuck behind a busy key's backlog. Needs API keys.
  `QueueOrder::Fifo` stays the default.
