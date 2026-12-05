### Added

- **giong**: an effect manifest (`Builder::effects`, feature `unstable-grants`) whose
  connect rules are all addresses and ranges now keeps the rings' connects to them from
  start-up, by a classic BPF filter on io_uring's `connect` (Linux 7.2.11; the report's
  `Layer::ConnectFilters`). The filter compares whole masked words, so a field the
  kernel leaves zero fails closed. On an io_uring runtime, `sandbox::seal` then refuses
  `connect(2)`, so the rings are the only way to connect, and the self-proof tries a
  ring connect to an address the manifest does not list. Kernels from 7.2 to 7.2.10
  (CVE-2026-99042) and older ones get no filter. Landlock's port rules still apply
  there, and `Sandbox::require` does not fail for the missing filter.
