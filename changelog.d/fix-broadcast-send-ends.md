### Fixed

- **giong**: `sync::broadcast::Sender::send` with more than 32 waiting receivers no longer
  wakes a receiver again that took the value and waits for the next one: with receivers on
  other threads that came back quickly enough, one send could go on for as long as they did.
