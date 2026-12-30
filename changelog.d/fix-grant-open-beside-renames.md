### Fixed

- **giong**: on Linux an open under a capability grant, for a path with `..` in it, could fail with
  "Resource temporarily unavailable" (`EAGAIN`) while other programs on the machine renamed files all
  the time. The kernel asks for another try then, and giong gave up after 16. It tries 128 times now.
  `fs::Root` refuses a path with `..` and never had this fault.
