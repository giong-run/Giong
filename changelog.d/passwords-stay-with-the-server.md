### Security

- **giong-redis** (`cluster`): a `Cluster` follows a redirection (`MOVED`, `ASK`) only to a node
  that the cluster itself lists. It connected to any address in the text of one, and sent the
  password there, also when a script had made the text up (`redis.error_reply`), so whoever could
  have a script run on the client's connection could learn the password. Such a redirection now
  comes back as the server's error. The documentation of `Config::sentinels` says who can make the
  sentinels name another server.
- **giong-http**: the client's error for a URL it cannot use (E1101) also leaves out a password
  with `://` in it.
