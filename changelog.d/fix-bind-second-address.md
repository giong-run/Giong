### Fixed

- **giong**: `bind` on Linux: when the process already holds the port on another IP address, an
  address of it that another process (of the same user) shares is refused with `AddrInUse`, as
  the first one is. The two processes were left to split the connections or datagrams.
