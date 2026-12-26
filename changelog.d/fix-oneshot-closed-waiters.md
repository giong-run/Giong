### Fixed

- **giong**: every task that waits in one `oneshot::Sender::closed` is woken when the
  receiver goes, not only the one that began to wait last.
