### Fixed

- **giong**: `ipc::connect` that fails because the process is out of descriptors no longer leaves
  the channel's memory mapped (up to 2 GiB of address space each time).
