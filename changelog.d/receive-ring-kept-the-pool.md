### Fixed

- **giong**: with io_uring on Linux 6.12 and newer, one kind of receive can no longer take every
  buffer of a worker's receive pool from the other. Stream receives take buffers from one ring;
  datagrams, and streams read one buffer at a time (after `recv_into`, or on a saturated worker),
  take them from another. A burst through the first ring to be used could lend it the whole pool,
  and the first receive through the other then waited with every buffer free, until the first
  kind received again: forever on a quiet worker. A **giong-http** server with its default
  configuration got there when 64 clients sent chunked 1 MB bodies to one worker at once: a
  later upload to that worker got no answer. Each ring now leaves the other the buffers it
  starts with.
