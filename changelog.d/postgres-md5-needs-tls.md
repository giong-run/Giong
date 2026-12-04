### Security

- **giong-postgres**: an MD5 password is no longer sent over a connection to another machine
  without TLS, as a clear-text one already was not: the salted MD5 answer lets anyone who reads
  it guess the password offline at one MD5 per guess (PostgreSQL 18 deprecates MD5 passwords).
  Connecting fails with `ErrorKind::Auth` and says how to fix it; `require_auth=md5` (or
  `Config::require_auth` naming `AuthMethod::Md5`) allows it again. Unix sockets, loopback
  addresses and TLS connections are unchanged.
