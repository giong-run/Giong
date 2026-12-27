### Fixed

- **giong-redis** (`sentinel`): a pool also sees a failover from before its subscription to
  `+switch-master` stood, which no event tells of: after its first connection was opened, or while
  it went from a sentinel that was lost to the next. It asks the sentinel where the primary is once
  the subscription is confirmed, and follows the answer. If the `config-epoch` says that this
  sentinel has not heard of the last failover, its answer is not followed, and the pool listens to it
  only until it finds one that has (sentinels with an ACL have to allow `SENTINEL MASTER` for that).
  Until now the pool stayed with the old primary, whose writes were lost, until the sentinels had
  made that one a replica.
- **giong-redis** (`sentinel`): a connection that a pool opens after a failover asks first the
  sentinel that told the pool of it. It asked the one that had answered the last connection, which
  could be another one that had not heard of the failover yet: the pool then went back to the old
  primary, and stayed there.
- **giong-redis** (`sentinel`): an event about a primary that the pool already goes to no longer
  costs it its connections.
- **giong-redis** (`sentinel`): a sentinel that ends each subscription as soon as it stands is asked
  again after a pause that grows from 25 ms to 5 s. It was asked in a loop, hundreds of times a
  second.
- **giong-redis** (`sentinel`): a pool also follows the failover of a master whose name has a space
  in it. Until now it took the event for one of another master.
