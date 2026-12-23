### Added

- **giong-gateway**: `Jobs`, a queue for work in bulk, behind the new cargo feature `jobs`
  (off by default; it needs Rust 1.89). A run lives in a folder: started again after a crash
  it sends only what is left, an answer your closure turns down is asked for again, and the
  report gives the cost of each accepted answer from the prices you set with `Model::price`
  (`"price"` in the file). The jobs go through the gateway's own queue and slots, with rate
  limits and a share of a fair queue of their own. New codes `GIONG-E4423` (the run's folder
  cannot be used) and `GIONG-E4424` (a job ID used for other content).
- **giong-gateway**: `Jobs` can send work that may wait through Anthropic's Message Batches API
  and OpenAI's Batch API, at half the price of its tokens: `Backend::batch` (`"batch"` in the
  file, off by default) and, for each job, `Job::finish_within` and `Job::provider_may_store`.
  A run takes the realtime lane where its prompt cache makes that cheaper, cancels a batch in
  time for its jobs' deadlines, finds a batch again whose submission a crash cut off instead of
  sending it twice, and deletes it at the provider once its answers are recorded.
  `Price::batch_factor` is what a batch costs of the usual price. New code `GIONG-E4425` (the
  provider refused a whole batch).
