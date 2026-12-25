### Fixed

- **giong-cli**: `giong dev` writes `.giong` again when it was deleted while it runs, as `git clean
  -fdx` does. `giong dev status` and `giong dev stop` said that nothing runs, and a second `giong
  dev` was refused the port by a service that nothing could name any more.
