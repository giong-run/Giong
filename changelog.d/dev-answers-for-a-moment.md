### Fixed

- **giong-cli**: `giong dev` no longer calls a service started because another `giong dev` looked
  whether the port is free. That look listens on the port for a moment; a start that found it there
  counted it as the answer of its own service, and said `serving` before the service listened, or
  when the port was then the other one's. It could also wait for all of `--ready-timeout` when the
  look came just before the start. Windows, and services that bind their port by themselves.
