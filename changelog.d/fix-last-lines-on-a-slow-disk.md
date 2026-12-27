### Fixed

- **giong-cli**: `giong dev` says why a service ended also when a busy disk holds up the log. Half a
  second after the end it took what it had read by then: a port in use was told as a panic to fix in
  the code (GIONG-E5017 in place of GIONG-E5014), without the service's last lines.
