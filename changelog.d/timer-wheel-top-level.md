### Fixed

- **giong**: a timer further away than the timer wheel's range (795 days) no longer delays
  other timers by up to 795 days. A "no limit" timeout (`Duration::MAX`, kept as a century)
  is such a timer. It waits in the wheel's top-level slot (12.4 days wide) of the time it was
  armed, and the wheel's search for the next slot to run started at that slot. So it hid the
  next top-level slot. While one was armed, a timer due more than 12.4 days ahead, or one
  crossing the next 12.4-day mark of the runtime's life (a `sleep` loop, a request timeout, an
  idle timeout), fired a whole wheel rotation late. A 3,650-day simulated soak with benign
  faults failed at day 795 on this, and now passes.
