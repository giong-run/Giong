### Fixed

- **giong-redis**: `Watch::exec` given up, or timed out, while it still waited for room to be sent
  (16 MiB of commands were waiting to be written) ends the watch with `UNWATCH`. The keys stayed
  watched, and a later transaction on that connection did not run if one of them had changed.
