### Fixed

- **giong**: a panic in the destructor of something captured by work that never started
  (`Handle::spawn_on`, `spawn_balanced`, `spawn_blocking`, `spawn_compute`) no longer cuts
  the end of the runtime short, which left the thread unable to start another runtime and
  other handles waiting, or ended the process.
