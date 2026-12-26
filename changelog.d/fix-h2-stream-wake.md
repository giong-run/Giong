### Fixed

- **giong-http**: the flag that queues a woken HTTP/2 stream is cleared with a swap, so that
  the memory model guarantees that a wake-up from another thread is seen. No lost wake-up
  was observed there; the same plain store did lose some in `giong::task::Scope`.
