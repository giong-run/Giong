### Changed

- **giong-postgres**: of its free connections the pool uses the one that was used last, for
  `get` and for shared statements. A connection whose session was still being reset used to
  count as busy, so a task that ran one transaction after the other changed the connection,
  and with it the server process, for nearly every one. Connections that a quiet time has no
  use for are left alone now and reach the idle timeout.
  The other side of it: what is sent right after a task that made hundreds of temporary tables
  waits until the reset has dropped them, even if another connection is idle.
