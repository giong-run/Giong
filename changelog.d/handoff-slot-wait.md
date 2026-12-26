### Fixed

- **giong-http**: at `Server::max_connections`, a hand-over that waits for a free place
  (`Server::handoff_path`, feature `unstable-handoff`) and the accept loop no longer take each
  other's wake-up: one of the two could wait on although places had come free.
