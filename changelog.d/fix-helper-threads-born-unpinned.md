### Fixed

- **giong**: with pinned workers, giong's own threads (blocking pools, lanes' blocking
  threads, the accept, signal and recording threads) now start with every CPU the process
  may use. Before, a thread started from a worker took that worker's one CPU and widened
  its CPUs only once it first ran, so on a busy machine it could wait its turn on the
  worker's CPU before then.
