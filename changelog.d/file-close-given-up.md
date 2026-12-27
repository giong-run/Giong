### Fixed

- **giong**: `File::close` closes the file also when it is given up while it waits for an I/O slot
  of a `Budget`, as its documentation promises. The descriptor stayed open for as long as the
  process ran.
