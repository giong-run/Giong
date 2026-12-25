### Fixed

- **giong**: a `task::Scope` no longer sleeps through a wake-up from another thread. The
  flag that says "this member is queued already" was cleared with a plain store before the
  member was polled, so a wake-up at that very moment could find it still set and leave,
  while the poll read the state from before it. It took a future that waits on lock-free
  state: for the body of a scope, 34 of 300,000 such wake-ups were lost on x86, now none.
  `TaskGroup` shares the flag and the fix.
