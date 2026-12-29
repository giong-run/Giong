### Fixed

- **giong-redis**: a `Pool` with sentinels follows a failover that the sentinel it listened to
  says nothing of. It listened to one sentinel at a time, and one that is frozen, or in Redis'
  TILT mode (30 s without doing anything, after a slow disk held it up for some seconds), keeps
  its connections open and announces no failover: the pool went on writing to the old primary,
  and those writes were lost, while the other sentinels had announced the new one. It now
  listens to all of them, on one connection each, and where they differ believes the one with
  the newest configuration
  ([#1334](https://github.com/giong-run/Giong/issues/1334)).
