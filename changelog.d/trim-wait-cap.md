### Fixed

- **giong**: `release_free_memory` waits at most 60 s between two `malloc_trim` calls of the
  process. The wait was a thousand times as long as the last trim took, so a thread stalled
  during one (a CPU quota running out, a busy host) could hold off the next for minutes,
  while every server with parked connections asked again each second. It also ignores a
  wait set on a clock that started again: giong-sim starts every run of a process at the
  same virtual time, and after the first hostile soak seed every later one in the same
  process was refused all releases and ran 14 times slower (97.6 s instead of 6.6 s for 521
  simulated days); three seeds in one process now take 6.8, 6.9 and 7.0 s.
