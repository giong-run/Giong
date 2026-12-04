### Security

- **giong-redis**: a password is no longer sent in clear text to another machine. With a
  password, a `redis://` connection to anything but a loopback address or a Unix socket
  fails as it opens (`GIONG-E3201`), before anything is sent, since anyone on the path
  could read the `AUTH`; giong-postgres and giong-mysql already keep this promise. To
  migrate, use `rediss://`, or, on a network you trust, add `?tls=disable` to the URL
  (`Config::tls(Tls::Disable)` in code).
